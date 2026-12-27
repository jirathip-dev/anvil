#![allow(
    clippy::print_stderr,
    reason = "daemon prints listening address and startup warnings to stderr"
)]

mod api;
mod browse;
mod git_http;
mod guard;
mod gzip;
pub mod mcp;
mod ui;

use anvil_core::AnvilService;
use anyhow::Result;
use api::AppState;
use axum::middleware::from_fn_with_state;
use axum::Router;
pub use guard::AllowedHost;
use std::net::SocketAddr;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::broadcast;

const DEFAULT_IMPORT_LIMIT_MB: usize = 128;

fn router_with_import_limit(
    service: Arc<AnvilService>,
    import_limit_mb: Option<NonZeroUsize>,
) -> (Router, broadcast::Sender<()>) {
    let import_limit = import_limit_mb
        .map_or(DEFAULT_IMPORT_LIMIT_MB, NonZeroUsize::get)
        .saturating_mul(1024 * 1024);
    let (events_tx, _) = broadcast::channel(64);
    let state = AppState {
        service,
        events_tx: events_tx.clone(),
    };
    let router = Router::new()
        .merge(api::router(import_limit))
        .merge(browse::router())
        .route_layer(from_fn_with_state(
            Arc::<gzip::GzipCache>::default(),
            gzip::compress_json,
        ))
        .merge(git_http::router())
        .merge(mcp::router())
        .with_state(state);
    (router, events_tx)
}

fn guarded_app(
    service: Arc<AnvilService>,
    policy: guard::Policy,
    ui_dir: Option<&PathBuf>,
    import_limit_mb: Option<NonZeroUsize>,
) -> Router {
    let (router, _) = router_with_import_limit(service, import_limit_mb);
    let router = match ui_dir {
        Some(dir) => ui::attach(router, dir.clone()),
        None => router,
    };
    guard::attach(router, policy)
}

/// Serve the API, git and MCP routes, and the SPA in `ui_dir`, to the bound address, loopback and `allowed_hosts`. A history import body may hold `import_limit_mb` MiB (default 128).
pub async fn serve(
    service: Arc<AnvilService>,
    bind: &str,
    allowed_hosts: &[AllowedHost],
    ui_dir: Option<PathBuf>,
    import_limit_mb: Option<NonZeroUsize>,
) -> Result<()> {
    if let Some(dir) = &ui_dir {
        anyhow::ensure!(dir.is_dir(), "--ui-dir {} is not a directory", dir.display());
    }
    let addr: SocketAddr = bind.parse()?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let addr = listener.local_addr()?;
    let policy = guard::Policy::new(addr, allowed_hosts);
    let router = guarded_app(service, policy, ui_dir.as_ref(), import_limit_mb);
    eprintln!("anvil listening on http://{addr}");
    if addr.ip().is_unspecified() && allowed_hosts.is_empty() {
        eprintln!("anvil answers only to loopback names; pass --allowed-host for each name or IP other devices use");
    }
    if let Some(dir) = &ui_dir {
        eprintln!("anvil serving ui from {}", dir.display());
    }
    if let Some(warning) = anvil_core::git::CommitIdentity::from_host().fallback_warning() {
        eprintln!("{warning}");
    }
    axum::serve(listener, router)
        .with_graceful_shutdown(async {
            drop(tokio::signal::ctrl_c().await);
        })
        .await?;
    Ok(())
}

#[cfg(test)]
#[path = "../../core/tests/it/support.rs"]
mod test_support;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{commit, git, init_work, temp_base, TempBase};
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use serde_json::{json, Value};
    use tokio_stream::StreamExt;
    use tower::ServiceExt;

    fn build_router(service: Arc<AnvilService>) -> (Router, broadcast::Sender<()>) {
        router_with_import_limit(service, None)
    }

    #[tokio::test]
    async fn api_and_mcp_bearer_auth_work() -> Result<()> {
        let dir = std::env::temp_dir().join("anvil-srv-test");
        let svc = Arc::new(AnvilService::open_memory(dir)?);
        let token = svc.create_agent_key("t3-code")?;
        let (app, _) = build_router(Arc::clone(&svc));

        assert_eq!(get(&app, "/api/v1/health").await?.0, StatusCode::OK);

        let (unauth, _) = post_mcp(&app, None, "tools/list", json!({})).await?;
        assert_eq!(unauth, StatusCode::UNAUTHORIZED);
        let (authed, body) = post_mcp(&app, Some(&token), "tools/list", json!({})).await?;
        assert_eq!(authed, StatusCode::OK);
        let tools = body.pointer("/result/tools").and_then(Value::as_array);
        assert_eq!(tools.map(Vec::len), Some(15));
        Ok(())
    }

    async fn post_mcp(app: &Router, token: Option<&str>, method: &str, params: Value) -> Result<(StatusCode, Value)> {
        let rpc = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        let mut req = json_request("POST", "/mcp", &rpc)?;
        if let Some(token) = token {
            let bearer = format!("Bearer {token}").parse()?;
            req.headers_mut().insert("authorization", bearer);
        }
        let (status, _, bytes) = send(app, req).await?;
        Ok((status, serde_json::from_slice(&bytes)?))
    }

    fn etag_of(headers: &axum::http::HeaderMap) -> Result<String> {
        let etag = header(headers, "etag").ok_or_else(|| anyhow::anyhow!("missing ETag"))?;
        Ok(etag.to_string())
    }

    async fn get(app: &Router, uri: &str) -> Result<(StatusCode, axum::http::HeaderMap, Vec<u8>)> {
        send(app, Request::get(uri).body(Body::empty())?).await
    }

    fn seeded_app(tag: &str) -> Result<(TempBase, Arc<AnvilService>, Router)> {
        let (base, svc) = seeded_service(tag)?;
        let (app, _) = build_router(Arc::clone(&svc));
        Ok((base, svc, app))
    }

    fn seeded_service(tag: &str) -> Result<(TempBase, Arc<AnvilService>)> {
        let base = temp_base(tag);
        let forge = base.join("forge");
        let work = base.join("work");
        let svc = Arc::new(AnvilService::open_memory(forge.clone())?);
        svc.create_repo("demo", "main", "test")?;
        init_work(&work, "main", &forge.join("demo.git").to_string_lossy())?;
        std::fs::create_dir_all(work.join("src"))?;
        std::fs::write(work.join("README.md"), "# hi\n")?;
        std::fs::write(work.join("src/a.rs"), "a\n")?;
        git(&work, &["add", "."])?;
        git(&work, &["commit", "-m", "init"])?;
        git(&work, &["checkout", "-b", "drover/issue-3"])?;
        std::fs::write(work.join("src/a.rs"), "a\nb\n")?;
        git(&work, &["commit", "-am", "more"])?;
        git(&work, &["push", "origin", "main", "drover/issue-3"])?;
        Ok((base, svc))
    }

    async fn get_json(app: &Router, uri: &str) -> Result<Value> {
        let (s, _, b) = get(app, uri).await?;
        anyhow::ensure!(s == StatusCode::OK, "{uri}: {s} {}", String::from_utf8_lossy(&b));
        Ok(serde_json::from_slice(&b)?)
    }

    #[tokio::test]
    async fn browse_branches_tree_blob_over_http() -> Result<()> {
        let (_base, _, app) = seeded_app("browse-tree")?;
        let br = get_json(&app, "/api/v1/repos/demo/branches").await?;
        assert_eq!(br.pointer("/0/name"), Some(&json!("main")));
        assert_eq!(br.pointer("/0/default"), Some(&json!(true)));
        assert_eq!(br.pointer("/1/ahead"), Some(&json!(1)));
        assert_eq!(br.pointer("/1/behind"), Some(&json!(0)));

        let t = get_json(&app, "/api/v1/repos/demo/tree/main").await?;
        assert_eq!(t.pointer("/entries/0/kind"), Some(&json!("tree")));
        assert_eq!(t.pointer("/readme/content"), Some(&json!("# hi\n")));
        let sub = get_json(&app, "/api/v1/repos/demo/tree/drover/issue-3/src").await?;
        assert_eq!(sub.pointer("/entries/0/path"), Some(&json!("src/a.rs")));

        let bl = get_json(&app, "/api/v1/repos/demo/blob/drover%2Fissue-3/src/a.rs").await?;
        assert_eq!(bl.pointer("/lines"), Some(&json!(2)));
        assert_eq!(bl.pointer("/binary"), Some(&json!(false)));
        Ok(())
    }

    const RAW_FILES: [(&str, &[u8], &str); 8] = [
        ("logo.png", b"\x89PNG\r\n\x1a\n\0\xff", "image/png"),
        ("photo.JPG", b"\xff\xd8\xff\xe0\0\x10JFIF", "image/jpeg"),
        ("photo.jpeg", b"\xff\xd8\xff\xe1\0", "image/jpeg"),
        ("anim.gif", b"GIF89a\x01\0\x01\0", "image/gif"),
        ("pic.webp", b"RIFF\x04\0\0\0WEBP", "image/webp"),
        ("art.svg", b"<svg><script>alert(1)</script></svg>\n", "image/svg+xml"),
        (
            "page.html",
            b"<script>alert(1)</script>\r\n",
            "application/octet-stream",
        ),
        ("LICENSE", b"caf\xe9\n", "application/octet-stream"),
    ];

    fn assert_contained(headers: &axum::http::HeaderMap, uri: &str) {
        assert_eq!(header(headers, "x-content-type-options"), Some("nosniff"), "{uri}");
        assert_eq!(
            header(headers, "content-security-policy"),
            Some("default-src 'none'; style-src 'unsafe-inline'; sandbox"),
            "{uri}"
        );
    }

    #[tokio::test]
    async fn raw_serves_exact_bytes_with_allowlisted_types() -> Result<()> {
        let (base, _, app) = seeded_app("raw")?;
        let work = base.join("work");
        std::fs::create_dir_all(work.join("img"))?;
        for (name, bytes, _) in RAW_FILES {
            std::fs::write(work.join("img").join(name), bytes)?;
        }
        let sha = commit(&work, "img/note.txt", "images")?;
        git(&work, &["push", "origin", "drover/issue-3"])?;

        for git_ref in ["drover/issue-3", "drover%2Fissue-3", &sha] {
            for (name, bytes, ctype) in RAW_FILES {
                let uri = format!("/api/v1/repos/demo/raw/{git_ref}/img/{name}");
                let (s, h, b) = get(&app, &uri).await?;
                assert_eq!(s, StatusCode::OK, "{uri}");
                assert_eq!(b, bytes, "{uri}");
                assert_eq!(header(&h, "content-type"), Some(ctype), "{uri}");
                assert_contained(&h, &uri);
            }
        }
        Ok(())
    }

    const FEATURE_ROUTES: [(&str, &[&str]); 11] = [
        ("repos", &["repos"]),
        ("issues", &["repos/demo/issues"]),
        ("prs", &["repos/demo/prs"]),
        ("checks", &["repos/demo/checks/{sha}"]),
        ("events", &["events"]),
        ("stream", &["stream"]),
        (
            "browse",
            &[
                "repos/demo/branches",
                "repos/demo/tree/main",
                "repos/demo/blob/main/README.md",
                "repos/demo/commits/main",
                "repos/demo/commit/{sha}",
                "repos/demo/compare/main...drover/issue-3",
                "repos/demo/search?q=hi",
            ],
        ),
        ("protection", &["repos/demo/protection"]),
        ("stats", &["repos/demo/stats", "repos/demo/stats/main"]),
        ("raw", &["repos/demo/raw/main/README.md"]),
        ("failing_prs", &["prs/failing"]),
    ];

    #[tokio::test]
    async fn health_lists_features_that_all_have_working_routes() -> Result<()> {
        let (base, _, app) = seeded_app("health-features")?;
        let sha = git(&base.join("work"), &["rev-parse", "main"])?;
        let health = get_json(&app, "/api/v1/health").await?;
        assert_eq!(
            health.pointer("/features"),
            Some(&json!(FEATURE_ROUTES.map(|(name, _)| name)))
        );
        for (name, paths) in FEATURE_ROUTES {
            for path in paths {
                let uri = format!("/api/v1/{}", path.replace("{sha}", &sha));
                let resp = app.clone().oneshot(Request::get(&uri).body(Body::empty())?).await?;
                assert_eq!(resp.status(), StatusCode::OK, "{name}: {uri}");
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn failing_prs_answers_over_http_and_names_an_unreadable_repo() -> Result<()> {
        let (base, svc, app) = seeded_app("failing-prs")?;
        let uri = "/api/v1/prs/failing";
        assert_eq!(get_json(&app, uri).await?, json!([]));

        let pr = svc.create_pr("demo", None, "drover/issue-3", "main", "More", "", false, "test")?;
        for (name, state) in [("lint", "fail"), ("test", "fail"), ("fmt", "pass"), ("docs", "pending")] {
            svc.set_check("demo", &pr.head_sha, name, state, "", "test")?;
        }
        let want = json!([{
            "repo": "demo",
            "number": pr.number,
            "title": "More",
            "head_branch": "drover/issue-3",
            "base_branch": "main",
            "head_sha": pr.head_sha,
            "updated_at": pr.updated_at,
            "failed_checks": 2,
        }]);
        assert_eq!(get_json(&app, uri).await?, want);

        std::fs::rename(base.join("forge/demo.git"), base.join("gone.git"))?;
        let (status, _, body) = get(&app, uri).await?;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        let err: Value = serde_json::from_slice(&body)?;
        assert!(error_text(&err).contains("repo `demo`"), "{err}");
        Ok(())
    }

    #[tokio::test]
    async fn health_without_features_is_unchanged_for_older_clients() -> Result<()> {
        let base = temp_base("health-old");
        let svc = Arc::new(AnvilService::open_memory(base.join("forge"))?);
        let (app, _) = build_router(svc);
        let mut health = get_json(&app, "/api/v1/health").await?;
        let features = health.as_object_mut().and_then(|fields| fields.remove("features"));
        assert!(features.is_some());
        assert_eq!(health, json!({ "ok": true, "service": "anvil" }));
        Ok(())
    }

    #[tokio::test]
    async fn raw_refusals_have_blob_statuses_and_safe_headers() -> Result<()> {
        let (base, _, app) = seeded_app("raw-err")?;
        let work = base.join("work");
        let limit = anvil_core::browse::MAX_RAW_BYTES;
        for (name, len) in [("fits.png", limit), ("over.png", limit + 1)] {
            std::fs::File::create(work.join(name))?.set_len(len)?;
        }
        commit(&work, "note.txt", "large files")?;
        git(&work, &["push", "origin", "drover/issue-3"])?;

        let fits = "/api/v1/repos/demo/raw/drover/issue-3/fits.png";
        let (s, h, _) = send(&app, Request::head(fits).body(Body::empty())?).await?;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(header(&h, "content-length"), Some(limit.to_string().as_str()));
        assert_contained(&h, fits);

        for (method, path, want) in [
            ("GET", "demo/raw/drover/issue-3/over.png", StatusCode::PAYLOAD_TOO_LARGE),
            ("GET", "demo/raw/main/nope.png", StatusCode::NOT_FOUND),
            ("GET", "demo/raw/nope/logo.png", StatusCode::NOT_FOUND),
            ("GET", "ghost/raw/main/logo.png", StatusCode::NOT_FOUND),
            ("GET", "demo/raw/main/src", StatusCode::BAD_REQUEST),
            ("GET", "demo/raw/main", StatusCode::BAD_REQUEST),
            ("GET", "demo/raw/main/%2e%2e/x", StatusCode::BAD_REQUEST),
            ("GET", "demo/raw/main/%ff", StatusCode::BAD_REQUEST),
            ("POST", "demo/raw/main/README.md", StatusCode::METHOD_NOT_ALLOWED),
        ] {
            let uri = format!("/api/v1/repos/{path}");
            let req = Request::builder().method(method).uri(&uri).body(Body::empty())?;
            let (s, h, _) = send(&app, req).await?;
            assert_eq!(s, want, "{method} {uri}");
            assert_contained(&h, &uri);
        }
        Ok(())
    }

    #[tokio::test]
    async fn browse_commits_commit_compare_over_http() -> Result<()> {
        let (_base, _, app) = seeded_app("browse-log")?;
        let log = get_json(&app, "/api/v1/repos/demo/commits/drover/issue-3?limit=1").await?;
        assert_eq!(log.pointer("/commits/0/summary"), Some(&json!("more")));
        assert_eq!(log.pointer("/has_more"), Some(&json!(true)));
        let sha = log
            .pointer("/commits/0/sha")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("no sha"))?
            .to_string();

        let c = get_json(&app, &format!("/api/v1/repos/demo/commit/{sha}")).await?;
        assert_eq!(c.pointer("/sha"), Some(&json!(sha)));
        assert_eq!(c.pointer("/files/0/additions"), Some(&json!(1)));
        assert!(c
            .pointer("/diff")
            .and_then(Value::as_str)
            .is_some_and(|d| d.contains("+b")));

        let cmp = get_json(&app, "/api/v1/repos/demo/compare/main...drover/issue-3").await?;
        assert_eq!(cmp.pointer("/ahead_by"), Some(&json!(1)));
        assert_eq!(cmp.pointer("/stats/files_changed"), Some(&json!(1)));
        Ok(())
    }

    #[tokio::test]
    async fn repo_stats_over_http_default_ref_and_cache() -> Result<()> {
        let (_base, _, app) = seeded_app("stats")?;
        let s = get_json(&app, "/api/v1/repos/demo/stats").await?;
        assert_eq!(s.pointer("/ref"), Some(&json!("main")));
        assert_eq!(s.pointer("/cached"), Some(&json!(false)));
        assert_eq!(s.pointer("/loc/prod_loc"), Some(&json!(1)));
        assert_eq!(s.pointer("/loc/docs_loc"), Some(&json!(1)));
        assert_eq!(s.pointer("/languages/1/language"), Some(&json!("Rust")));
        assert_eq!(s.pointer("/largest_files/0/path"), Some(&json!("src/a.rs")));
        assert_eq!(s.pointer("/checks/state"), Some(&json!("none")));
        let again = get_json(&app, "/api/v1/repos/demo/stats/main").await?;
        assert_eq!(again.pointer("/cached"), Some(&json!(true)));
        assert_eq!(again.pointer("/commit"), s.pointer("/commit"));
        let branch = get_json(&app, "/api/v1/repos/demo/stats/drover/issue-3").await?;
        assert_eq!(branch.pointer("/ref"), Some(&json!("drover/issue-3")));
        assert_eq!(branch.pointer("/loc/prod_loc"), Some(&json!(2)));
        for missing in ["/api/v1/repos/demo/stats/nope", "/api/v1/repos/ghost/stats"] {
            assert_eq!(get(&app, missing).await?.0, StatusCode::NOT_FOUND, "{missing}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn browse_errors_map_to_status_codes() -> Result<()> {
        let (_base, _, app) = seeded_app("browse-err")?;
        for (uri, want) in [
            ("/api/v1/repos/demo/tree/main/nope", StatusCode::NOT_FOUND),
            ("/api/v1/repos/nope/branches", StatusCode::NOT_FOUND),
            ("/api/v1/repos/demo/tree/main/%2e%2e/x", StatusCode::BAD_REQUEST),
            ("/api/v1/repos/demo/commit/--all", StatusCode::BAD_REQUEST),
            ("/api/v1/repos/demo/compare/main", StatusCode::BAD_REQUEST),
            ("/api/v1/repos/..%2Fetc/branches", StatusCode::BAD_REQUEST),
        ] {
            assert_eq!(get(&app, uri).await?.0, want, "{uri}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn ui_dir_serves_assets_with_spa_fallback() -> Result<()> {
        let base = temp_base("ui");
        let ui_dir = base.join("ui");
        std::fs::create_dir_all(ui_dir.join("assets"))?;
        std::fs::write(ui_dir.join("index.html"), "<!doctype html><div id=app></div>")?;
        std::fs::write(ui_dir.join("assets/app.js"), "console.log(1)")?;
        std::fs::write(base.join("secret.txt"), "nope")?;
        let svc = Arc::new(AnvilService::open_memory(base.join("forge"))?);
        let (app, _) = build_router(svc);
        let app = ui::attach(app, ui_dir);

        let (s, h, b) = get(&app, "/assets/app.js").await?;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(b, b"console.log(1)");
        assert_eq!(header(&h, "content-type"), Some("text/javascript; charset=utf-8"));
        assert_eq!(header(&h, "cache-control"), Some("public, max-age=0, must-revalidate"));
        assert!(h.get("etag").is_some(), "expected ETag header on static asset");

        for spa in [
            "/",
            "/demo/pulls/3",
            "/demo/issues/1",
            "/demo/tree/main/src/lib.rs",
            "/../secret.txt",
        ] {
            let (s, h, b) = get(&app, spa).await?;
            assert_eq!(s, StatusCode::OK, "{spa}");
            assert!(b.starts_with(b"<!doctype html>"), "{spa}");
            assert_eq!(header(&h, "cache-control"), Some("public, max-age=0, must-revalidate"));
            assert!(h.get("etag").is_some(), "expected ETag header on SPA route {spa}");
        }

        assert_eq!(get(&app, "/api/v1/health").await?.0, StatusCode::OK);
        let (s, _, b) = get(&app, "/api/v1/nope").await?;
        assert_eq!(s, StatusCode::NOT_FOUND);
        assert!(!b.starts_with(b"<!doctype html>"));
        assert_eq!(get(&app, "/git").await?.0, StatusCode::NOT_FOUND);
        Ok(())
    }

    fn header<'a>(headers: &'a axum::http::HeaderMap, name: &str) -> Option<&'a str> {
        headers.get(name).and_then(|v| v.to_str().ok())
    }

    fn ui_app(tag: &str) -> Result<(TempBase, std::path::PathBuf, Router)> {
        let base = temp_base(tag);
        let ui_dir = base.join("ui");
        std::fs::create_dir_all(ui_dir.join("@"))?;
        std::fs::write(ui_dir.join("index.html"), "<!doctype html><div id=app>v1</div>")?;
        std::fs::write(ui_dir.join("@/bundle.js"), "console.log(1)")?;
        let svc = Arc::new(AnvilService::open_memory(base.join("forge"))?);
        let (app, _) = build_router(svc);
        Ok((base, ui_dir.clone(), ui::attach(app, ui_dir)))
    }

    async fn send(app: &Router, req: Request<Body>) -> Result<(StatusCode, axum::http::HeaderMap, Vec<u8>)> {
        let resp = app.clone().oneshot(req).await?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024).await?;
        Ok((status, headers, bytes.to_vec()))
    }

    fn json_request(method: &str, uri: &str, payload: &Value) -> Result<Request<Body>> {
        let req = Request::builder().method(method).uri(uri);
        let req = req.header("content-type", "application/json");
        Ok(req.body(Body::from(payload.to_string()))?)
    }

    async fn ui_expect(
        app: &Router,
        (method, uri): (&str, &str),
        tag: Option<&str>,
        want: (StatusCode, &str),
    ) -> Result<axum::http::HeaderMap> {
        let mut req = Request::builder().method(method).uri(uri);
        if let Some(tag) = tag {
            req = req.header("if-none-match", tag);
        }
        let (s, h, b) = send(app, req.body(Body::empty())?).await?;
        assert_eq!((s, std::str::from_utf8(&b)?), want, "{method} {uri} {tag:?}");
        Ok(h)
    }

    const BUNDLE: (&str, &str) = ("GET", "/@/bundle.js");
    const BUNDLE_V1: (StatusCode, &str) = (StatusCode::OK, "console.log(1)");
    const UNCHANGED: (StatusCode, &str) = (StatusCode::NOT_MODIFIED, "");

    #[tokio::test]
    async fn bug_62_ui_assets_support_etag_conditional_304() -> Result<()> {
        let (_base, _, app) = ui_app("ui-etag")?;

        let h = ui_expect(&app, BUNDLE, None, BUNDLE_V1).await?;
        assert_eq!(header(&h, "cache-control"), Some("public, max-age=0, must-revalidate"));
        let etag = etag_of(&h)?;

        for header_val in [etag.clone(), format!("W/{etag}"), format!("\"old\", {etag}")] {
            let h = ui_expect(&app, BUNDLE, Some(&header_val), UNCHANGED).await?;
            assert_eq!(header(&h, "etag"), Some(etag.as_str()));
            assert_eq!(header(&h, "cache-control"), Some("public, max-age=0, must-revalidate"));
        }

        let head = ("HEAD", "/@/bundle.js");
        ui_expect(&app, head, Some(&etag), UNCHANGED).await?;
        let h = ui_expect(&app, head, Some("\"stale\""), (StatusCode::OK, "")).await?;
        assert_eq!(header(&h, "content-length"), Some("14"));

        Ok(())
    }

    #[tokio::test]
    async fn ui_etag_invalidates_on_change_and_covers_spa_shell() -> Result<()> {
        let (_base, ui_dir, app) = ui_app("ui-etag-bust")?;

        let h = ui_expect(&app, BUNDLE, Some("\"stale\""), BUNDLE_V1).await?;
        let etag = etag_of(&h)?;

        std::fs::write(ui_dir.join("@/bundle.js"), "console.log(2)")?;
        let h = ui_expect(&app, BUNDLE, Some(&etag), (StatusCode::OK, "console.log(2)")).await?;
        assert_ne!(header(&h, "etag"), Some(etag.as_str()));

        let shell = (StatusCode::OK, "<!doctype html><div id=app>v1</div>");
        let h = ui_expect(&app, ("GET", "/demo/pulls/3"), None, shell).await?;
        let html_etag = etag_of(&h)?;
        ui_expect(&app, ("GET", "/"), Some(&html_etag), UNCHANGED).await?;

        Ok(())
    }

    #[tokio::test]
    async fn ui_etag_does_not_split_quoted_commas_into_wildcard() -> Result<()> {
        let (_base, _, app) = ui_app("ui-etag-quoted-comma")?;

        let h = ui_expect(&app, BUNDLE, Some("\"a,*,b\""), BUNDLE_V1).await?;
        let etag = etag_of(&h)?;

        ui_expect(&app, BUNDLE, Some(&format!("\"a,*,b\", {etag}")), UNCHANGED).await?;

        Ok(())
    }

    async fn get_with(
        app: &Router,
        method: &str,
        uri: &str,
        extra: &[(&str, &str)],
    ) -> Result<(StatusCode, axum::http::HeaderMap, Vec<u8>)> {
        let mut req = Request::builder().method(method).uri(uri);
        for (name, value) in extra {
            req = req.header(*name, *value);
        }
        send(app, req.body(Body::empty())?).await
    }

    async fn gunzip(bytes: Vec<u8>) -> Result<Vec<u8>> {
        let mut cmd = tokio::process::Command::new("gzip");
        cmd.arg("-dc");
        let out = git_http::output_with_input(cmd, bytes.into()).await?;
        anyhow::ensure!(
            out.status.success(),
            "gzip -dc: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(out.stdout)
    }

    const GZIP: (&str, &str) = ("accept-encoding", "gzip, deflate, br");

    #[tokio::test]
    async fn ui_files_are_gzipped_when_accepted_and_revalidate_per_variant() -> Result<()> {
        let (_base, ui_dir, app) = ui_app("ui-gzip")?;
        let wasm = b"\0asm\x01\0\0\0 anvil".repeat(4000);
        std::fs::write(ui_dir.join("@/app.wasm"), &wasm)?;
        let uri = "/@/app.wasm";

        let (_, plain, body) = get(&app, uri).await?;
        assert_eq!(body, wasm);
        assert_eq!(header(&plain, "content-encoding"), None);
        assert_eq!(header(&plain, "vary"), Some("accept-encoding"));

        let (status, gzipped, body) = get_with(&app, "GET", uri, &[GZIP]).await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(header(&gzipped, "content-encoding"), Some("gzip"));
        assert_eq!(header(&gzipped, "content-type"), Some("application/wasm"));
        assert_eq!(header(&gzipped, "vary"), Some("accept-encoding"));
        assert!(body.len() < wasm.len());
        let sent = body.len().to_string();
        assert_eq!(gunzip(body).await?, wasm);

        let (_, head, body) = get_with(&app, "HEAD", uri, &[GZIP]).await?;
        assert_eq!(body, b"");
        assert_eq!(header(&head, "content-length"), Some(sent.as_str()));
        assert_eq!(header(&head, "content-encoding"), Some("gzip"));

        let (plain_tag, gzip_tag) = (etag_of(&plain)?, etag_of(&gzipped)?);
        assert_ne!(plain_tag, gzip_tag);
        let identity = ("accept-encoding", "identity");
        for (encoding, tag, want) in [
            (identity, &plain_tag, StatusCode::NOT_MODIFIED),
            (GZIP, &gzip_tag, StatusCode::NOT_MODIFIED),
            (identity, &gzip_tag, StatusCode::OK),
            (GZIP, &plain_tag, StatusCode::OK),
        ] {
            let (status, h, body) = get_with(&app, "GET", uri, &[encoding, ("if-none-match", tag)]).await?;
            assert_eq!(status, want, "{encoding:?} {tag}");
            assert_eq!(header(&h, "vary"), Some("accept-encoding"));
            if want == StatusCode::NOT_MODIFIED {
                assert_eq!(body, b"");
                assert_eq!(header(&h, "etag"), Some(tag.as_str()));
                assert_eq!(header(&h, "content-encoding"), None);
            }
        }

        std::fs::write(ui_dir.join("@/app.wasm"), b"\0asm v2".repeat(4000))?;
        let (status, _, body) = get_with(&app, "GET", uri, &[GZIP, ("if-none-match", &gzip_tag)]).await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(gunzip(body).await?, b"\0asm v2".repeat(4000));
        Ok(())
    }

    #[tokio::test]
    async fn ui_images_and_tiny_files_stay_plain() -> Result<()> {
        let (_base, ui_dir, app) = ui_app("ui-gzip-skip")?;
        std::fs::write(ui_dir.join("@/icon.png"), "p".repeat(4000))?;
        for (uri, vary) in [("/@/icon.png", None), ("/@/bundle.js", Some("accept-encoding"))] {
            let (status, h, _) = get_with(&app, "GET", uri, &[GZIP]).await?;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(header(&h, "content-encoding"), None, "{uri}");
            assert_eq!(header(&h, "vary"), vary, "{uri}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn large_json_answers_are_gzipped_and_git_is_left_alone() -> Result<()> {
        let (_base, svc, app) = seeded_app("json-gzip")?;
        svc.create_issue("demo", "big", &"phone ".repeat(20_000), &[], "test")?;
        svc.create_issue("demo", "small", "", &[], "test")?;

        let uri = "/api/v1/repos/demo/issues/1";
        let (_, h, plain) = get(&app, uri).await?;
        assert_eq!(header(&h, "content-encoding"), None);
        assert_eq!(header(&h, "vary"), Some("accept-encoding"));
        let (status, h, body) = get_with(&app, "GET", uri, &[GZIP]).await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(header(&h, "content-encoding"), Some("gzip"));
        assert_eq!(header(&h, "content-type"), Some("application/json"));
        assert_eq!(header(&h, "content-length"), Some(body.len().to_string().as_str()));
        assert!(body.len() < plain.len());
        assert_eq!(gunzip(body).await?, plain);

        let (_, h, _) = get_with(&app, "GET", "/api/v1/repos/demo/issues/2", &[GZIP]).await?;
        assert_eq!(header(&h, "content-encoding"), None);

        let refs = "/git/demo.git/info/refs?service=git-upload-pack";
        let (_, plain_headers, plain) = get(&app, refs).await?;
        let (status, h, body) = get_with(&app, "GET", refs, &[GZIP]).await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!((h, body), (plain_headers, plain));
        Ok(())
    }

    async fn post_json(app: &axum::Router, uri: &str, payload: &Value) -> Result<(StatusCode, Value)> {
        send_json(app, "POST", uri, payload).await
    }

    async fn send_json(app: &axum::Router, method: &str, uri: &str, payload: &Value) -> Result<(StatusCode, Value)> {
        let (status, _, bytes) = send(app, json_request(method, uri, payload)?).await?;
        Ok((status, serde_json::from_slice(&bytes)?))
    }

    async fn send_ok(app: &axum::Router, method: &str, uri: &str, payload: &Value) -> Result<Value> {
        let (status, body) = send_json(app, method, uri, payload).await?;
        assert_eq!(status, StatusCode::OK, "{method} {uri} {payload}: {body}");
        Ok(body)
    }

    async fn assert_http_err(
        app: &Router,
        (method, uri): (&str, &str),
        payload: &Value,
        (want, msg): (StatusCode, &str),
    ) -> Result<()> {
        let (status, err) = send_json(app, method, uri, payload).await?;
        assert_eq!(status, want, "{method} {uri} {payload}: {err}");
        assert!(error_text(&err).contains(msg), "{method} {uri} {payload}: {err}");
        Ok(())
    }

    async fn open_pr(app: &axum::Router, payload: Value) -> Result<(Value, u64)> {
        let pr = post_ok(app, "/api/v1/repos/demo/prs", &payload).await?;
        let number = pr.get("number").and_then(Value::as_u64);
        let number = number.ok_or_else(|| anyhow::anyhow!("expected PR number: {pr}"))?;
        Ok((pr, number))
    }

    async fn post_ok(app: &axum::Router, uri: &str, payload: &Value) -> Result<Value> {
        send_ok(app, "POST", uri, payload).await
    }

    #[tokio::test]
    async fn bug_1_rest_pr_create_persists_issue_link() -> Result<()> {
        let (_base, svc) = seed_feature_branch("pr", std::time::Duration::from_secs(2))?;
        svc.create_issue("demo", "Add b.txt", "", &[], "test")?;
        let (app, _) = build_router(Arc::clone(&svc));

        let pr_payload = |extra: Value| -> Value {
            let mut payload = json!({ "head_branch": "feat/1", "base_branch": "staging", "title": "Add b.txt" });
            if let (Some(obj), Value::Object(more)) = (payload.as_object_mut(), extra) {
                obj.extend(more);
            }
            payload
        };
        let cases = [
            (pr_payload(json!({ "issue": 1 })), Some(1)),
            (pr_payload(json!({ "body": "Fixes #1" })), Some(1)),
            (pr_payload(json!({})), None),
            (pr_payload(json!({ "body": "Fixes #999" })), None),
        ];

        for (payload, want) in cases {
            let (pr, number) = open_pr(&app, payload).await?;
            assert_eq!(pr.get("issue").and_then(Value::as_u64), want);
            assert_eq!(svc.get_pr("demo", number)?.issue, want);
            svc.update_pr("demo", number, None, None, None, Some("closed"), "test")?;
        }

        let (status, err) = post_json(&app, "/api/v1/repos/demo/prs", &pr_payload(json!({ "issue": 999 }))).await?;
        assert!(
            !status.is_success(),
            "nonexistent explicit issue must be rejected: {err}"
        );
        assert!(err.to_string().contains("#999 not found"), "{err}");

        Ok(())
    }

    #[tokio::test]
    async fn rest_pr_update_edits_title_and_body() -> Result<()> {
        let (_base, svc, app) = seeded_app("pr-update")?;
        let new_pr =
            json!({ "head_branch": "drover/issue-3", "base_branch": "main", "title": "b", "body": "Fixes #3" });
        let (_, n) = open_pr(&app, new_pr).await?;
        let uri = format!("/api/v1/repos/demo/prs/{n}");

        let body = "## For humans\n\nAdds b.\n";
        let edited = send_ok(&app, "PATCH", &uri, &json!({ "body": body })).await?;
        assert_eq!(edited.get("body"), Some(&json!(body)));
        assert_eq!(edited.get("title"), Some(&json!("b")));

        let retitled = send_ok(&app, "PATCH", &uri, &json!({ "title": "Add b", "actor": "lane" })).await?;
        assert_eq!(retitled.get("title"), Some(&json!("Add b")));
        assert_eq!(retitled.get("body"), Some(&json!(body)));
        assert_eq!(get_json(&app, &uri).await?.get("title"), Some(&json!("Add b")));

        let (s, e) = send_json(&app, "PATCH", &uri, &json!({})).await?;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{e}");
        for missing in ["/api/v1/repos/demo/prs/999", "/api/v1/repos/nope/prs/1"] {
            let (s, e) = send_json(&app, "PATCH", missing, &json!({ "body": "x" })).await?;
            assert_eq!(s, StatusCode::NOT_FOUND, "{missing}: {e}");
        }

        let via_mcp = json!({ "repo": "demo", "number": n, "body": "via mcp" });
        call_mcp_ok(&svc, "anvil_pr_update", &via_mcp)?;
        assert_eq!(svc.get_pr("demo", n)?.body, "via mcp");
        assert_eq!(svc.get_pr("demo", n)?.title, "Add b");
        for (bad, want) in [
            (json!({ "repo": "demo", "number": n }), "nothing to update"),
            (json!({ "repo": "demo", "number": 999, "title": "x" }), "#999 not found"),
        ] {
            assert_mcp_err(&svc, "anvil_pr_update", &bad, want)?;
        }

        Ok(())
    }

    #[tokio::test]
    async fn rest_endpoints_ignore_unrelated_fields() -> Result<()> {
        let (_base, svc, app) = seeded_app("ignored-fields")?;
        let issue = svc.create_issue("demo", "Old issue", "", &[], "test")?;
        let pr = svc.create_pr("demo", None, "drover/issue-3", "main", "Old PR", "", false, "test")?;

        let pr_uri = format!("/api/v1/repos/demo/prs/{}", pr.number);
        let args = json!({ "title": "new", "labels": [{ "name": "bug" }], "merge_sha": 123 });
        let updated_pr = send_ok(&app, "PATCH", &pr_uri, &args).await?;
        assert_eq!(updated_pr.get("title"), Some(&json!("new")));

        let issue_uri = format!("/api/v1/repos/demo/issues/{}", issue.number);
        let args = json!({ "title": "new", "draft": "yes" });
        let updated_issue = send_ok(&app, "PATCH", &issue_uri, &args).await?;
        assert_eq!(updated_issue.get("title"), Some(&json!("new")));

        let args = json!({ "body": "ok", "line": "12", "file_path": 99, "side": true });
        let comment = post_ok(&app, &format!("{issue_uri}/comments"), &args).await?;
        assert_eq!(comment.get("body"), Some(&json!("ok")));

        Ok(())
    }

    #[tokio::test]
    async fn rest_pr_draft_create_toggle_and_block_merge() -> Result<()> {
        let (_base, _, app) = seeded_app("pr-draft")?;

        let ready = json!({ "head_branch": "drover/issue-3", "base_branch": "staging", "title": "Ready" });
        let (ready_pr, _) = open_pr(&app, ready).await?;
        assert_eq!(ready_pr.get("draft"), Some(&json!(false)));

        let draft = json!({ "head_branch": "drover/issue-3", "base_branch": "main", "title": "WIP", "draft": true });
        let (draft_pr, n) = open_pr(&app, draft).await?;
        assert_eq!(draft_pr.get("draft"), Some(&json!(true)));
        let uri = format!("/api/v1/repos/demo/prs/{n}");
        let merge_uri = format!("{uri}/merge");

        assert_eq!(get_json(&app, &uri).await?.get("draft"), Some(&json!(true)));
        assert_eq!(
            get_json(&app, "/api/v1/repos/demo/prs").await?.pointer("/0/draft"),
            Some(&json!(true))
        );

        let blocked = (StatusCode::CONFLICT, "cannot merge a draft pull request");
        assert_http_err(&app, ("POST", &merge_uri), &json!({ "allow_main": true }), blocked).await?;

        let ready = send_ok(&app, "PATCH", &uri, &json!({ "draft": false })).await?;
        assert_eq!(ready.get("draft"), Some(&json!(false)));
        let back_to_draft = send_ok(&app, "PATCH", &uri, &json!({ "draft": true })).await?;
        assert_eq!(back_to_draft.get("draft"), Some(&json!(true)));
        send_ok(&app, "PATCH", &uri, &json!({ "draft": false })).await?;

        let merged = post_ok(&app, &merge_uri, &json!({ "allow_main": true })).await?;
        assert_eq!(merged.get("state"), Some(&json!("merged")));
        assert_eq!(merged.get("draft"), Some(&json!(false)));

        Ok(())
    }

    #[tokio::test]
    async fn rest_pr_close_reopen_and_duplicate_conflicts() -> Result<()> {
        let (_base, _, app) = seeded_app("pr-close")?;
        let prs = "/api/v1/repos/demo/prs";
        let new_pr = json!({ "head_branch": "drover/issue-3", "base_branch": "main", "title": "First" });

        let (_, first) = open_pr(&app, new_pr.clone()).await?;
        let first_uri = format!("{prs}/{first}");
        let dup = "PR demo #1 is already open from `drover/issue-3` into `main`";
        assert_http_err(&app, ("POST", prs), &new_pr, (StatusCode::CONFLICT, dup)).await?;

        let (s, bad) = send_json(&app, "PATCH", &first_uri, &json!({ "state": "merged" })).await?;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{bad}");
        let closed = send_ok(&app, "PATCH", &first_uri, &json!({ "state": "closed" })).await?;
        assert_eq!(closed.get("state"), Some(&json!("closed")));
        assert_eq!(closed.get("merge_sha"), Some(&Value::Null));
        assert_eq!(get_json(&app, prs).await?, json!([]));

        let (_, second) = open_pr(&app, new_pr.clone()).await?;
        let second_uri = format!("{prs}/{second}");
        let (s, e) = send_json(&app, "PATCH", &first_uri, &json!({ "state": "open" })).await?;
        assert_eq!(s, StatusCode::CONFLICT, "{e}");

        let merge_uri = format!("{second_uri}/merge");
        let merged = post_ok(&app, &merge_uri, &json!({ "allow_main": true })).await?;
        for state in ["open", "closed"] {
            let want = (StatusCode::BAD_REQUEST, "cannot be closed or reopened");
            assert_http_err(&app, ("PATCH", &second_uri), &json!({ "state": state }), want).await?;
        }
        assert_eq!(get_json(&app, &second_uri).await?, merged);

        let reopened = send_ok(&app, "PATCH", &first_uri, &json!({ "state": "open" })).await?;
        assert_eq!(reopened.get("state"), Some(&json!("open")));

        Ok(())
    }

    #[tokio::test]
    async fn bug_89_mcp_pr_update_closes_and_reopens_but_never_a_merged_pr() -> Result<()> {
        let (_base, svc) = seeded_service("mcp-close")?;
        let pr = svc.create_pr("demo", None, "drover/issue-3", "main", "Close me", "", false, "test")?;
        let with_state = |state: Value| json!({ "repo": "demo", "number": pr.number, "state": state });

        for bad in [json!("merged"), json!("")] {
            assert_mcp_err(&svc, "anvil_pr_update", &with_state(bad), "`state` must be")?;
        }
        let not_text = with_state(json!(1));
        assert_mcp_err(&svc, "anvil_pr_update", &not_text, "`state` must be a string")?;
        for state in ["closed", "open"] {
            let updated = call_mcp_ok(&svc, "anvil_pr_update", &with_state(json!(state)))?;
            assert_eq!(updated.get("state"), Some(&json!(state)));
        }

        svc.merge_pr("demo", pr.number, true, "test")?;
        for state in ["closed", "open"] {
            assert_mcp_err(&svc, "anvil_pr_update", &with_state(json!(state)), "is merged")?;
        }
        assert_eq!(svc.get_pr("demo", pr.number)?.state, "merged");

        Ok(())
    }

    fn call_mcp_raw(svc: &AnvilService, name: &str, args: &Value) -> Result<(bool, String)> {
        let req = mcp::RpcRequest {
            jsonrpc: Some("2.0".into()),
            id: Some(json!(1)),
            method: "tools/call".into(),
            params: json!({ "name": name, "arguments": args }),
        };
        let res = mcp::handle_request(svc, "agent", &req)
            .and_then(|r| r.result)
            .ok_or_else(|| anyhow::anyhow!("expected MCP result for {name}"))?;
        let is_err = res
            .get("isError")
            .and_then(Value::as_bool)
            .ok_or_else(|| anyhow::anyhow!("missing isError in MCP result for {name}"))?;
        let text = res
            .pointer("/content/0/text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        Ok((is_err, text))
    }

    fn call_mcp_json(svc: &AnvilService, name: &str, args: &Value) -> Result<(bool, Value)> {
        let (is_err, text) = call_mcp_raw(svc, name, args)?;
        let body = serde_json::from_str(&text).unwrap_or_else(|_| json!(text));
        Ok((is_err, body))
    }

    fn assert_mcp_err(svc: &AnvilService, name: &str, args: &Value, want: &str) -> Result<()> {
        let (is_err, msg) = call_mcp_raw(svc, name, args)?;
        assert!(is_err, "expected MCP error for {name}: {msg}");
        assert!(msg.contains(want), "expected `{want}` in `{msg}`");
        Ok(())
    }

    #[tokio::test]
    async fn mcp_pr_draft_create_toggle_and_block_merge() -> Result<()> {
        let (_base, svc) = seeded_service("mcp-draft")?;

        let draft = json!({
            "repo": "demo", "head_branch": "drover/issue-3", "base_branch": "main",
            "title": "WIP", "draft": true
        });
        let created = call_mcp_ok(&svc, "anvil_pr_create", &draft)?;
        assert_eq!(created.get("draft"), Some(&json!(true)));
        let n = created.get("number").and_then(Value::as_u64).unwrap_or_default();
        let listed = call_mcp_ok(&svc, "anvil_prs_list", &json!({ "repo": "demo" }))?;
        assert_eq!(listed.pointer("/0/draft"), Some(&json!(true)));

        let merge = json!({ "repo": "demo", "number": n, "allow_main": true });
        assert_mcp_err(&svc, "anvil_pr_merge", &merge, "cannot merge a draft pull request")?;
        let ready = json!({ "repo": "demo", "number": n, "draft": false });
        let ready = call_mcp_ok(&svc, "anvil_pr_update", &ready)?;
        assert_eq!(ready.get("draft"), Some(&json!(false)));
        let merged = call_mcp_ok(&svc, "anvil_pr_merge", &merge)?;
        assert_eq!(merged.get("state"), Some(&json!("merged")));

        Ok(())
    }

    #[tokio::test]
    async fn bug_67_mcp_refuses_mistyped_optional_args_and_changes_nothing() -> Result<()> {
        let (_base, svc) = seeded_service("mcp-mistyped")?;
        let pr = svc.create_pr("demo", None, "drover/issue-3", "main", "Original", "", false, "test")?;
        let mut cases = vec![
            ("anvil_pr_create", "issue", json!("42"), "a non-negative integer"),
            ("anvil_pr_merge", "allow_main", json!("true"), "a boolean"),
            ("anvil_prs_list", "open", json!("false"), "a boolean"),
            ("anvil_issues_list", "open", json!("false"), "a boolean"),
            ("anvil_issue_create", "labels", json!([123]), "an array of strings"),
            ("anvil_issue_update", "labels", json!("bug"), "an array of strings"),
            ("anvil_mirror_push", "leak_check", json!("false"), "a boolean"),
        ];
        for bad in [json!("true"), json!("false"), json!(0), json!(1), json!(null)] {
            cases.push(("anvil_pr_create", "draft", bad.clone(), "a boolean"));
            cases.push(("anvil_pr_update", "draft", bad, "a boolean"));
        }
        for (tool, key, value, kind) in cases {
            let args = json!({
                "repo": "demo", "number": pr.number, "title": "x", "remote_url": "/x",
                "head_branch": "drover/issue-3", key: value
            });
            assert_mcp_err(&svc, tool, &args, &format!("`{key}` must be {kind}"))?;
        }
        assert_eq!(json!(svc.list_prs("demo", false)?), json!([pr]));
        assert_eq!(svc.list_issues("demo", false)?.len(), 0);
        Ok(())
    }

    async fn queued_events(stream: &mut axum::body::BodyDataStream) -> Result<String> {
        let mut text = String::new();
        while let Ok(Some(chunk)) = tokio::time::timeout(std::time::Duration::ZERO, stream.next()).await {
            text.push_str(std::str::from_utf8(&chunk?)?);
        }
        Ok(text)
    }

    #[tokio::test]
    async fn bug_67_mcp_ticks_the_stream_only_after_a_successful_write() -> Result<()> {
        let (base, svc, app) = seeded_app("mcp-ticks")?;
        let mirror = base.join("mirror.git").to_string_lossy().into_owned();
        git(&base, &["init", "--bare", &mirror])?;
        let token = svc.create_agent_key("ticks")?;
        let req = Request::get("/api/v1/stream").body(Body::empty())?;
        let mut stream = app.clone().oneshot(req).await?.into_body().into_data_stream();
        assert_eq!(queued_events(&mut stream).await?, "event: update\ndata: init\n\n");

        let sha = git(&base.join("work"), &["rev-parse", "HEAD"])?;
        let pr = json!({ "head_branch": "drover/issue-3", "base_branch": "main", "title": "b" });
        let writes = [
            ("anvil_repo_create", json!({ "name": "fresh" })),
            ("anvil_issue_create", json!({ "title": "a" })),
            ("anvil_issue_update", json!({ "number": 1, "body": "" })),
            ("anvil_issue_comment", json!({ "number": 1, "body": "hi" })),
            ("anvil_pr_create", pr),
            ("anvil_pr_update", json!({ "number": 2, "body": "" })),
            ("anvil_check_set", json!({ "sha": sha, "name": "ci", "state": "pass" })),
            ("anvil_mirror_push", json!({ "remote_url": mirror })),
            ("anvil_pr_merge", json!({ "number": 2, "allow_main": true })),
        ];
        let reads = [
            ("anvil_repos_list", json!({})),
            ("anvil_issues_list", json!({})),
            ("anvil_issue_get", json!({ "number": 1 })),
            ("anvil_prs_list", json!({ "open": false })),
            ("anvil_pr_diff", json!({ "number": 2 })),
            ("anvil_checks_list", json!({ "sha": sha })),
        ];
        assert_eq!(writes.len() + reads.len(), mcp::tool_definitions().len());

        let tick = "event: update\ndata: tick\n\n";
        let refused = writes.clone().map(|(tool, _)| (tool, json!({}), true, ""));
        let written = writes.map(|(tool, args)| (tool, args, false, tick));
        let read = reads.map(|(tool, args)| (tool, args, false, ""));
        let missing = [("anvil_issue_get", json!({ "number": 99 }), true, "")];
        for (tool, mut args, is_error, events) in refused.into_iter().chain(written).chain(read).chain(missing) {
            args.as_object_mut().map(|o| o.insert("repo".into(), json!("demo")));
            let call = json!({ "name": tool, "arguments": args });
            let (_, body) = post_mcp(&app, Some(&token), "tools/call", call).await?;
            let refused = body.pointer("/result/isError");
            assert_eq!(refused, Some(&json!(is_error)), "{tool}: {body}");
            assert_eq!(queued_events(&mut stream).await?, events, "{tool}: {body}");
        }
        Ok(())
    }

    fn call_mcp_ok(svc: &AnvilService, name: &str, args: &Value) -> Result<Value> {
        let (is_err, body) = call_mcp_json(svc, name, args)?;
        anyhow::ensure!(!is_err, "unexpected MCP error for {name}: {body}");
        Ok(body)
    }

    fn assert_mcp_pr_empty_body_updates(svc: &AnvilService) -> Result<()> {
        let args = json!({
            "repo": "demo", "head_branch": "drover/issue-3", "base_branch": "main",
            "title": "WIP", "body": "old text", "draft": true
        });
        let created = call_mcp_ok(svc, "anvil_pr_create", &args)?;
        let pr_n = created.get("number").and_then(Value::as_u64).unwrap_or_default();

        let args = json!({ "repo": "demo", "number": pr_n, "body": "", "draft": false });
        let cleared_ready = call_mcp_ok(svc, "anvil_pr_update", &args)?;
        assert_eq!(cleared_ready.get("body"), Some(&json!("")));
        assert_eq!(cleared_ready.get("draft"), Some(&json!(false)));
        assert_eq!(cleared_ready.get("title"), Some(&json!("WIP")));
        let stored_pr = svc.get_pr("demo", pr_n)?;
        assert_eq!((stored_pr.body.as_str(), stored_pr.draft), ("", false));

        let with_body = |body: Value| json!({ "repo": "demo", "number": pr_n, "body": body });
        call_mcp_ok(svc, "anvil_pr_update", &with_body(json!("replacement")))?;
        assert_eq!(svc.get_pr("demo", pr_n)?.body, "replacement");
        let cleared_only = call_mcp_ok(svc, "anvil_pr_update", &with_body(json!("")))?;
        assert_eq!(cleared_only.get("body"), Some(&json!("")));
        assert_eq!(svc.get_pr("demo", pr_n)?.body, "");

        for bad_body in [json!(null), json!(123)] {
            assert_mcp_err(svc, "anvil_pr_update", &with_body(bad_body), "`body` must be a string")?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn bug_67_mcp_updates_preserve_explicit_empty_strings() -> Result<()> {
        let (_base, svc) = seeded_service("mcp-empty-body")?;
        assert_mcp_pr_empty_body_updates(&svc)?;

        let issue = svc.create_issue("demo", "Issue title", "old issue body", &[], "test")?;
        let args = json!({ "repo": "demo", "number": issue.number, "body": "" });
        let updated_issue = call_mcp_ok(&svc, "anvil_issue_update", &args)?;
        assert_eq!(updated_issue.get("body"), Some(&json!("")));
        assert_eq!(updated_issue.get("title"), Some(&json!("Issue title")));
        assert_eq!(svc.get_issue("demo", issue.number)?.body, "");

        Ok(())
    }

    async fn assert_issue_refused(svc: &Arc<AnvilService>, args: Value, want: StatusCode, msg: &str) -> Result<()> {
        let repo = args.get("repo").and_then(Value::as_str).unwrap_or_default();
        let (method, path, tool) = match args.get("number") {
            Some(n) => ("PATCH", format!("/{n}"), "anvil_issue_update"),
            None => ("POST", String::new(), "anvil_issue_create"),
        };
        let (app, _) = build_router(Arc::clone(svc));
        let uri = format!("/api/v1/repos/{repo}/issues{path}");
        assert_http_err(&app, (method, &uri), &args, (want, msg)).await?;
        assert_mcp_err(svc, tool, &args, msg)
    }

    #[tokio::test]
    async fn bug_109_issue_writes_refuse_unknown_repos_states_and_blank_titles() -> Result<()> {
        let (_base, svc) = seeded_service("issue-refused")?;
        let bad = StatusCode::BAD_REQUEST;
        let lost = json!({ "repo": "ghost", "title": "lost" });
        assert_issue_refused(&svc, lost, StatusCode::NOT_FOUND, "repo `ghost` not found").await?;
        assert_eq!(svc.recent_events(Some("ghost"), 10)?.len(), 0);
        svc.create_repo("ghost", "main", "test")?;
        assert_eq!(svc.list_issues("ghost", false)?.len(), 0);

        let before = serde_json::to_value(svc.create_issue("demo", "a", "text", &[], "test")?)?;
        for state in ["close", "done", "closed ", ""] {
            let args = json!({ "repo": "demo", "number": 1, "state": state, "body": "x" });
            assert_issue_refused(&svc, args, bad, "`open` or `closed`").await?;
        }
        for title in ["", " \t\n"] {
            assert_issue_refused(&svc, json!({ "repo": "demo", "title": title }), bad, "`title`").await?;
            let args = json!({ "repo": "demo", "number": 1, "title": title });
            assert_issue_refused(&svc, args, bad, "`title` must not be blank").await?;
        }
        assert_eq!(serde_json::to_value(svc.list_issues("demo", false)?)?, json!([before]));

        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bug_83_a_short_or_uppercase_sha_check_satisfies_a_required_check() -> Result<()> {
        for (len, over_mcp) in [(10, false), (10, true), (40, false), (40, true)] {
            let r = Reviewed::seed("check-sha")?;
            let (svc, app, head) = (&r.svc, &r.app, &r.head);
            svc.set_protection("demo", None, Some(&["ci".to_string()]), None, "test")?;
            let sha: String = head.to_uppercase().chars().take(len).collect();
            let uri = format!("/api/v1/repos/demo/checks/{sha}");
            let args = json!({ "repo": "demo", "sha": sha, "name": "ci", "state": "PASS" });
            let (run, listed) = if over_mcp {
                let run = call_mcp_ok(svc, "anvil_check_set", &args)?;
                (run, call_mcp_ok(svc, "anvil_checks_list", &args)?)
            } else {
                (post_ok(app, &uri, &args).await?, get_json(app, &uri).await?)
            };
            assert_eq!(run.get("sha"), Some(&json!(head)));
            assert_eq!(run.get("state"), Some(&json!("pass")));
            assert_eq!(listed, json!([run]), "{sha}");
            let events = serde_json::to_string(&svc.recent_events(Some("demo"), 1)?)?;
            assert!(events.contains("check.updated") && events.contains(head), "{events}");
            post_ok(app, &format!("/api/v1/repos/demo/prs/{}/merge", r.n), &json!({})).await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn bug_83_check_writes_refuse_unknown_repos_commits_and_states_and_store_nothing() -> Result<()> {
        let (base, svc, app) = seeded_app("check-refused")?;
        let head = &git(&base.join("work"), &["rev-parse", "HEAD"])?;
        let unknown = &"0".repeat(40);
        let (bad, lost) = (StatusCode::BAD_REQUEST, StatusCode::NOT_FOUND);
        for (repo, sha, state, want, msg) in [
            ("ghost", "not-a-sha", "pass", lost, "repo `ghost` not found"),
            ("ghost", head, "pass", lost, "repo `ghost` not found"),
            ("demo", "main", "pass", bad, "invalid commit sha"),
            ("demo", unknown, "pass", lost, "does not name exactly one commit"),
            ("demo", head, "bogus", bad, "`pending`, `pass` or `fail`"),
            ("demo", head, "success", bad, "`pending`, `pass` or `fail`"),
        ] {
            let args = json!({ "repo": repo, "sha": sha, "name": "ci", "state": state });
            let uri = format!("/api/v1/repos/{repo}/checks/{sha}");
            assert_http_err(&app, ("POST", &uri), &args, (want, msg)).await?;
            assert_mcp_err(&svc, "anvil_check_set", &args, msg)?;
            let listed = if state == "pass" { want } else { StatusCode::OK };
            assert_eq!(get(&app, &uri).await?.0, listed, "GET {uri}");
        }
        svc.create_repo("ghost", "main", "test")?;
        assert_eq!(get(&app, &format!("/api/v1/repos/ghost/checks/{head}")).await?.0, lost);
        assert_eq!(svc.list_checks("demo", head)?.len(), 0);
        assert!(!svc.recent_events(None, 50)?.iter().any(|e| e.kind == "check.updated"));
        Ok(())
    }

    #[tokio::test]
    async fn issues_with_a_legacy_state_stay_readable_and_can_be_repaired() -> Result<()> {
        let base = temp_base("issue-legacy-state");
        let db = base.join("anvil.db");
        let svc = Arc::new(AnvilService::open(base.join("forge"), &db)?);
        svc.create_repo("demo", "main", "test")?;
        svc.create_issue("demo", "a", "", &[], "test")?;
        let store = anvil_core::db::AnvilStore::open(&db)?;
        let (app, _) = build_router(Arc::clone(&svc));
        let uri = "/api/v1/repos/demo/issues/1";

        for (sent, stored) in [("CLOSED", "closed"), ("Open", "open")] {
            for over_mcp in [false, true] {
                store.update_issue("demo", 1, None, None, Some("done"), None)?;
                assert_eq!(get_json(&app, uri).await?.get("state"), Some(&json!("done")));
                let issue = if over_mcp {
                    let args = json!({ "repo": "demo", "number": 1, "state": sent });
                    call_mcp_ok(&svc, "anvil_issue_update", &args)?
                } else {
                    send_ok(&app, "PATCH", uri, &json!({ "state": sent })).await?
                };
                assert_eq!(issue.get("state"), Some(&json!(stored)));
                assert_eq!(issue.get("closed_at").is_some_and(Value::is_i64), stored == "closed");
                assert_eq!(svc.list_issues("demo", true)?.len(), usize::from(stored == "open"));
            }
        }

        Ok(())
    }

    #[tokio::test]
    async fn search_api_over_http() -> Result<()> {
        let (_base, _, app) = seeded_app("search")?;
        let r = get_json(&app, "/api/v1/repos/demo/search?q=B&ref=drover/issue-3").await?;
        assert_eq!(r.pointer("/ref"), Some(&json!("drover/issue-3")));
        assert_eq!(r.pointer("/matches/0/path"), Some(&json!("src/a.rs")));
        assert_eq!(r.pointer("/matches/0/line"), Some(&json!(2)));
        assert_eq!(r.pointer("/matches/0/text"), Some(&json!("b")));
        let f = get_json(&app, "/api/v1/repos/demo/search?q=a.rs").await?;
        assert_eq!(f.pointer("/files/0/path"), Some(&json!("src/a.rs")));
        let all = get_json(&app, "/api/v1/search?q=hi&limit=5").await?;
        assert_eq!(all.pointer("/matches/0/repo"), Some(&json!("demo")));
        assert_eq!(all.pointer("/repos_searched"), Some(&json!(1)));
        for (uri, want) in [
            ("/api/v1/repos/demo/search?q=", StatusCode::BAD_REQUEST),
            ("/api/v1/repos/demo/search", StatusCode::BAD_REQUEST),
            (
                "/api/v1/repos/demo/search?q=x&ref=--output%3D%2Ftmp%2Fx",
                StatusCode::BAD_REQUEST,
            ),
            ("/api/v1/repos/demo/search?q=x&ref=nope", StatusCode::NOT_FOUND),
            ("/api/v1/repos/nope/search?q=x", StatusCode::NOT_FOUND),
            ("/api/v1/search?q=%0A", StatusCode::BAD_REQUEST),
        ] {
            let (s, _, b) = get(&app, uri).await?;
            assert_eq!(s, want, "{uri}: {}", String::from_utf8_lossy(&b));
        }
        Ok(())
    }

    #[tokio::test]
    async fn pr_line_comments_over_http() -> Result<()> {
        let (_base, _, app) = seeded_app("pr-comments")?;
        let new_pr = json!({ "head_branch": "drover/issue-3", "base_branch": "main", "title": "b" });
        let (_, n) = open_pr(&app, new_pr).await?;
        let uri = format!("/api/v1/repos/demo/prs/{n}/comments");

        let general = post_ok(&app, &uri, &json!({ "author": "a", "body": "overall fine" })).await?;
        assert!(general.get("file_path").is_none(), "{general}");
        let inline = json!({ "author": "b", "body": "why b?", "file_path": "src/a.rs", "line": 2, "side": "new" });
        let inline = post_ok(&app, &uri, &inline).await?;
        assert_eq!(inline.get("line"), Some(&json!(2)));

        let listed = get_json(&app, &uri).await?;
        assert_eq!(listed.pointer("/0/body"), Some(&json!("overall fine")));
        assert_eq!(listed.pointer("/1/file_path"), Some(&json!("src/a.rs")));
        assert_eq!(listed.pointer("/1/side"), Some(&json!("new")));
        let via_issue = get_json(&app, &format!("/api/v1/repos/demo/issues/{n}/comments")).await?;
        assert_eq!(via_issue.as_array().map(Vec::len), Some(2), "{via_issue}");

        for bad in [
            json!({ "body": "x", "file_path": "src/a.rs" }),
            json!({ "body": "x", "file_path": "src/a.rs", "line": 1, "side": "left" }),
            json!({ "body": "x", "file_path": "../x", "line": 1 }),
        ] {
            let (s, e) = post_json(&app, &uri, &bad).await?;
            assert_eq!(s, StatusCode::BAD_REQUEST, "{bad} -> {e}");
        }
        let (s, _) = post_json(&app, "/api/v1/repos/demo/prs/999/comments", &json!({ "body": "x" })).await?;
        assert_eq!(s, StatusCode::NOT_FOUND, "a missing PR is 404, not 400");
        let (s, e) = post_json(&app, &uri, &json!({ "body": "x", "file_path": "nope.rs", "line": 1 })).await?;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{e}");
        for missing in ["demo/prs/999", "nope/prs/1"] {
            let uri = format!("/api/v1/repos/{missing}/comments");
            assert_eq!(get(&app, &uri).await?.0, StatusCode::NOT_FOUND, "{uri}");
        }
        Ok(())
    }

    fn push_change(work: &std::path::Path, content: &str) -> Result<String> {
        let sha = commit(work, "f.txt", content)?;
        git(work, &["push", "-q", "-u", "origin", "HEAD"])?;
        Ok(sha)
    }

    type Served = (
        TempBase,
        std::path::PathBuf,
        Arc<AnvilService>,
        tokio::task::JoinHandle<std::io::Result<()>>,
    );

    async fn serve_demo(tag: &str) -> Result<Served> {
        let base = temp_base(tag);
        let work = base.join("work");
        let svc = Arc::new(AnvilService::open_memory(base.join("forge"))?);
        svc.create_repo("demo", "staging", "test")?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let app = guarded_app(
            Arc::clone(&svc),
            guard::Policy::new(listener.local_addr()?, &[]),
            None,
            None,
        );
        let remote = format!("http://{}/git/demo.git", listener.local_addr()?);
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        init_work(&work, "staging", &remote)?;
        Ok((base, work, svc, server))
    }

    fn assert_refused((pushed, stderr): (bool, String), want: &str) {
        assert!(!pushed && stderr.contains(want), "expected `{want}`: {stderr}");
    }

    fn git_try(dir: &std::path::Path, args: &[&str]) -> Result<(bool, String)> {
        let out = std::process::Command::new("git")
            .current_dir(dir)
            .env_remove("ANVIL_INTERNAL_MERGE")
            .env_remove("ANVIL_OWNER_TOKEN")
            .args(args)
            .output()?;
        Ok((out.status.success(), String::from_utf8_lossy(&out.stderr).into_owned()))
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn smart_http_push_enforces_branch_protection() -> Result<()> {
        let (_base, work, svc, server) = serve_demo("protect").await?;
        let seeded = push_change(&work, "base")?;
        assert_refused(push_change_try(&work, "direct")?, "direct push");
        git(&work, &["reset", "-q", "--hard", &seeded])?;
        git(&work, &["commit", "-q", "--amend", "-m", "rewritten"])?;
        let force = git_try(&work, &["push", "-q", "--force", "origin", "staging"])?;
        assert_refused(force, "force-push");
        assert_eq!(
            svc.get_protection("demo")?.protected_branches,
            ["main", "master", "staging"]
        );

        git(&work, &["checkout", "-q", "-b", "drover/issue-9"])?;
        push_change(&work, "feature")?;
        let replace = git_try(&work, &["push", "origin", &format!("HEAD:refs/replace/{seeded}")])?;
        assert_refused(replace, "only branches and tags");
        let token = svc.rotate_owner_token("demo", "test")?;
        let opt = format!("anvil-owner-token={token}");
        let promoted = git_try(&work, &["push", "-q", "-o", &opt, "origin", "+HEAD:staging"])?;
        assert_refused(promoted, "force-push");
        git(&work, &["reset", "-q", "--hard", &seeded])?;
        std::fs::write(work.join("f.txt"), "hotfix")?;
        git(&work, &["commit", "-qam", "hotfix"])?;
        let hotfix = git_try(&work, &["push", "-q", "-o", &opt, "origin", "HEAD:staging"])?;
        assert!(hotfix.0, "{}", hotfix.1);

        svc.set_protection("demo", None, None, Some(true), "test")?;
        git(&work, &["checkout", "-q", "-b", "drover/issue-37"])?;
        std::fs::write(work.join("f.txt"), "ai")?;
        let message = "feat\n\nCo-Authored-By: Claude <noreply@anthropic.com>";
        git(&work, &["commit", "-qam", message])?;
        let ai_push = git_try(&work, &["push", "-q", "origin", "HEAD"])?;
        assert_refused(ai_push, "AI Co-Authored-By");

        server.abort();
        Ok(())
    }

    fn push_change_try(work: &std::path::Path, content: &str) -> Result<(bool, String)> {
        std::fs::write(work.join("f.txt"), content)?;
        git(work, &["commit", "-qam", content])?;
        git_try(work, &["push", "-q", "origin", "HEAD"])
    }

    #[tokio::test]
    async fn protection_api_reads_and_patches_settings() -> Result<()> {
        let base = temp_base("protect-api");
        let svc = Arc::new(AnvilService::open_memory(base.join("forge"))?);
        svc.create_repo("demo", "staging", "test")?;
        let (app, _) = build_router(Arc::clone(&svc));
        let uri = "/api/v1/repos/demo/protection";

        let got = get_json(&app, uri).await?;
        assert_eq!(got.get("require_checks"), Some(&json!([])));
        assert_eq!(got.get("reject_co_authored_by"), Some(&json!(false)));

        let patch = json!({ "require_checks": ["gatekeeper"], "reject_co_authored_by": true });
        send_ok(&app, "PATCH", uri, &patch).await?;
        let stored = svc.get_protection("demo")?;
        assert_eq!(stored.require_checks, ["gatekeeper"]);
        assert_eq!(stored.protected_branches, ["main", "master", "staging"]);
        assert!(stored.reject_co_authored_by);

        let bad = json!({ "protected_branches": ["$(touch pwned)"] });
        let (s, e) = send_json(&app, "PATCH", uri, &bad).await?;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{e}");

        let missing = "/api/v1/repos/missing/protection";
        assert_eq!(get(&app, missing).await?.0, StatusCode::NOT_FOUND);
        let (s, e) = send_json(&app, "PATCH", missing, &json!({ "require_checks": [] })).await?;
        assert_eq!(s, StatusCode::NOT_FOUND, "{e}");

        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bug_91_weakening_protection_over_http_needs_the_owner_token() -> Result<()> {
        let (base, work, svc, server) = serve_demo("weaken").await?;
        push_change(&work, "base")?;
        svc.set_protection("demo", None, Some(&["ci".into(), "lint".into()]), Some(true), "test")?;
        let (app, _) = build_router(Arc::clone(&svc));
        let uri = "/api/v1/repos/demo/protection";
        let patch = |payload: &Value, token: Option<&str>| {
            let mut req = json_request("PATCH", uri, payload)?;
            if let Some(token) = token {
                req.headers_mut().insert("x-anvil-owner-token", token.parse()?);
            }
            anyhow::Ok(send(&app, req))
        };
        let hook = base.join("forge/demo.git/hooks/pre-receive");
        let weaker = [
            json!({ "protected_branches": [] }),
            json!({ "protected_branches": ["main", "master", "release/*"] }),
            json!({ "require_checks": ["ci", "extra"] }),
            json!({ "reject_co_authored_by": false }),
        ];

        let mut token = None;
        for (sent, want) in [
            (None, "anvil repos protect"),
            (Some("guess"), "anvil repos protect"),
            (None, "X-Anvil-Owner-Token"),
            (Some(""), "not the repo's owner token"),
            (Some("guess"), "not the repo's owner token"),
        ] {
            if want != "anvil repos protect" && token.is_none() {
                token = Some(svc.rotate_owner_token("demo", "test")?);
            }
            let before = (svc.get_protection("demo")?, std::fs::read(&hook)?);
            for payload in &weaker {
                let (s, _, body) = patch(payload, sent)?.await?;
                let body = String::from_utf8_lossy(&body);
                assert!(
                    s == StatusCode::FORBIDDEN && body.contains(want),
                    "{payload}: {s} {body}"
                );
            }
            assert_eq!((svc.get_protection("demo")?, std::fs::read(&hook)?), before);
        }
        assert_refused(push_change_try(&work, "direct")?, "direct push");

        let stronger = json!({
            "protected_branches": ["release/*", "STAGING", "master", "main"],
            "require_checks": ["extra", "lint", "ci"],
            "reject_co_authored_by": true,
        });
        assert_eq!(patch(&stronger, None)?.await?.0, StatusCode::OK);
        assert_eq!(svc.get_protection("demo")?.require_checks, ["extra", "lint", "ci"]);

        for payload in &weaker {
            assert_eq!(patch(payload, token.as_deref())?.await?.0, StatusCode::OK, "{payload}");
        }
        let weakened = svc.get_protection("demo")?;
        assert_eq!(weakened.require_checks, ["ci", "extra"]);
        assert!(!weakened.reject_co_authored_by);
        let pushed = git_try(&work, &["push", "-q", "origin", "HEAD"])?;
        assert!(pushed.0, "{}", pushed.1);
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn another_spelling_of_a_repo_is_not_found_over_http() -> Result<()> {
        let (base, svc, app) = seeded_app("spelling")?;
        svc.set_protection("demo", None, Some(&["ci".to_string()]), None, "test")?;
        let hook = base.join("forge/demo.git/hooks/pre-receive");
        let before = std::fs::read(&hook)?;
        let new_pr = json!({ "head_branch": "drover/issue-3", "base_branch": "dev", "title": "t" });
        let pr = post_ok(&app, "/api/v1/repos/demo/prs", &new_pr).await?;
        let sha = pr.get("head_sha").and_then(Value::as_str).unwrap_or_default();

        for path in [
            "protection",
            "issues",
            "issues/1",
            "issues/1/comments",
            "prs",
            "prs/1",
            "prs/1/diff",
            "prs/1/comments",
            &format!("checks/{sha}"),
            "branches",
            "tree/main",
            "blob/main/README.md",
            "raw/main/README.md",
            "commits/main",
            &format!("commit/{sha}"),
            "compare/main...drover/issue-3",
            "search?q=a",
            "stats",
            "stats/main",
        ] {
            let (s, _, b) = get(&app, &format!("/api/v1/repos/DEMO/{path}")).await?;
            assert_eq!(s, StatusCode::NOT_FOUND, "{path}: {}", String::from_utf8_lossy(&b));
        }
        for (method, path, payload) in [
            ("PATCH", "protection", json!({ "require_checks": [] })),
            ("POST", "issues", json!({ "title": "t" })),
            ("PATCH", "issues/1", json!({ "title": "t" })),
            ("POST", "issues/1/comments", json!({ "body": "b" })),
            ("POST", "prs", new_pr),
            ("PATCH", "prs/1", json!({ "title": "t" })),
            ("POST", "prs/1/comments", json!({ "body": "b" })),
            ("POST", "prs/1/merge", json!({})),
            ("POST", "prs/1/merge-reviewed", json!({ "expected_head": sha })),
            (
                "POST",
                &format!("checks/{sha}"),
                json!({ "name": "ci", "state": "pass" }),
            ),
            ("POST", "mirror", json!({ "remote_url": "unused" })),
        ] {
            let (s, e) = send_json(&app, method, &format!("/api/v1/repos/DEMO/{path}"), &payload).await?;
            assert_eq!(s, StatusCode::NOT_FOUND, "{method} {path}: {e}");
        }

        let taken = (StatusCode::BAD_REQUEST, "`demo.git` already exists");
        assert_http_err(&app, ("POST", "/api/v1/repos"), &json!({ "name": "DEMO" }), taken).await?;
        assert_eq!(std::fs::read(&hook)?, before);
        assert_eq!(svc.get_pr("demo", 1)?.state, "open");
        assert_eq!(svc.get_protection("demo")?.require_checks, ["ci"]);
        Ok(())
    }

    #[tokio::test]
    async fn mirror_refuses_a_git_option_as_the_remote_with_400() -> Result<()> {
        let (_base, _, app) = seeded_app("mirror-option")?;
        let body = json!({ "remote_url": "--receive-pack=touch", "leak_check": false });
        let want = (StatusCode::BAD_REQUEST, "invalid remote url");
        assert_http_err(&app, ("POST", "/api/v1/repos/demo/mirror"), &body, want).await
    }

    #[tokio::test]
    async fn bug_66_webhook_add_refuses_a_non_http_url_with_400_and_stores_nothing() -> Result<()> {
        let (_base, _, app) = seeded_app("webhook-url")?;
        for url in ["file:///etc/passwd", "-o/tmp/x", "http://"] {
            let want = (StatusCode::BAD_REQUEST, "invalid webhook url");
            assert_http_err(&app, ("POST", "/api/v1/webhooks"), &json!({ "url": url }), want).await?;
        }
        let hooks = get_json(&app, "/api/v1/webhooks").await?;
        assert_eq!(hooks, json!([]));
        Ok(())
    }

    async fn status(app: &Router, method: &str, uri: &str, headers: &[(&str, &str)], body: &str) -> Result<StatusCode> {
        let mut req = Request::builder().method(method).uri(uri);
        for (name, value) in headers {
            req = req.header(*name, *value);
        }
        Ok(send(app, req.body(Body::from(body.to_owned()))?).await?.0)
    }

    fn guarded(svc: &Arc<AnvilService>, ui_dir: Option<&PathBuf>) -> Result<Router> {
        let extra = ["forge.example".parse()?, "dev.example:5173".parse()?];
        let policy = guard::Policy::new("127.0.0.1:7781".parse()?, &extra);
        Ok(guarded_app(Arc::clone(svc), policy, ui_dir, None))
    }

    #[tokio::test]
    async fn bug_82_foreign_host_is_refused_everywhere_but_mcp() -> Result<()> {
        let (base, svc) = seeded_service("guard-host")?;
        std::fs::write(base.join("index.html"), "ui")?;
        let app = guarded(&svc, Some(&base.to_path_buf()))?;
        let refs = "/git/demo.git/info/refs?service=git-upload-pack";
        for (host, want) in [
            ("127.0.0.1:7781", StatusCode::OK),
            ("LOCALHOST:7781", StatusCode::OK),
            ("[::1]:7781", StatusCode::OK),
            ("forge.example", StatusCode::OK),
            ("forge.example:7781", StatusCode::OK),
            ("dev.example:5173", StatusCode::OK),
            ("dev.example", StatusCode::FORBIDDEN),
            ("forge.example:9999", StatusCode::FORBIDDEN),
            ("attacker.example:7781", StatusCode::FORBIDDEN),
            ("127.0.0.1:7781@attacker.example", StatusCode::FORBIDDEN),
            ("localhost.attacker.example:7781", StatusCode::FORBIDDEN),
            ("127.0.0.1", StatusCode::FORBIDDEN),
            ("", StatusCode::FORBIDDEN),
        ] {
            for uri in ["/api/v1/repos", refs, "/"] {
                assert_eq!(
                    status(&app, "GET", uri, &[("host", host)], "").await?,
                    want,
                    "{host} {uri}"
                );
            }
        }
        let twice = [("host", "localhost:7781"), ("host", "attacker.example")];
        assert_eq!(status(&app, "GET", refs, &twice, "").await?, StatusCode::FORBIDDEN);
        assert_eq!(status(&app, "GET", refs, &[], "").await?, StatusCode::FORBIDDEN);
        let absolute = "http://attacker.example/api/v1/repos";
        let own = [("host", "localhost:7781")];
        assert_eq!(status(&app, "GET", absolute, &own, "").await?, StatusCode::FORBIDDEN);
        let mcp = [("host", "attacker.example"), ("content-type", "application/json")];
        let call = r#"{"method":"tools/list"}"#;
        assert_eq!(
            status(&app, "POST", "/mcp", &mcp, call).await?,
            StatusCode::UNAUTHORIZED
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bug_82_cross_site_writes_are_refused_and_change_nothing() -> Result<()> {
        let (_base, svc, n) = seed_mergeable_pr("guard-origin", std::time::Duration::from_secs(2))?;
        let app = guarded(&svc, None)?;
        let merge = format!("/api/v1/repos/demo/prs/{n}/merge");
        let issues = "/api/v1/repos/demo/issues";
        let (host, json) = (("host", "127.0.0.1:7781"), ("content-type", "application/json"));
        for foreign in [
            ("origin", "https://evil.example"),
            ("origin", "null"),
            ("origin", "http://localhost:3000"),
            ("origin", "https://forge.example:9999"),
            ("sec-fetch-site", "cross-site"),
            ("sec-fetch-site", "same-site"),
        ] {
            for (uri, body) in [(merge.as_str(), "{}"), (issues, r#"{"title":"t"}"#)] {
                let got = status(&app, "POST", uri, &[host, json, foreign], body).await?;
                assert_eq!(got, StatusCode::FORBIDDEN, "{foreign:?} {uri}");
            }
        }
        assert_eq!(svc.get_pr("demo", n)?.state, "open");
        assert_eq!(svc.list_issues("demo", false)?.len(), 0);
        for own in [
            ("origin", "http://127.0.0.1:7781"),
            ("origin", "https://forge.example"),
            ("origin", "http://dev.example:5173"),
            ("sec-fetch-site", "same-origin"),
            ("accept", "*/*"),
        ] {
            let got = status(&app, "POST", issues, &[host, json, own], r#"{"title":"t"}"#).await?;
            assert_eq!(got, StatusCode::OK, "{own:?}");
        }
        assert_eq!(status(&app, "POST", &merge, &[host, json], "{}").await?, StatusCode::OK);
        Ok(())
    }

    #[tokio::test]
    async fn every_post_route_needs_a_json_content_type() -> Result<()> {
        let (_base, svc) = seeded_service("guard-json")?;
        let app = guarded(&svc, None)?;
        for path in [
            "repos",
            "webhooks",
            "repos/demo/issues",
            "repos/demo/issues/1/comments",
            "repos/demo/prs",
            "repos/demo/prs/1/comments",
            "repos/demo/prs/1/merge",
            "repos/demo/prs/1/merge-reviewed",
            "repos/demo/checks/abc",
            "repos/demo/mirror",
        ] {
            let uri = format!("/api/v1/{path}");
            for kind in [("accept", "*/*"), ("content-type", "text/plain")] {
                let got = status(&app, "POST", &uri, &[("host", "localhost:7781"), kind], "").await?;
                assert_eq!(got, StatusCode::UNSUPPORTED_MEDIA_TYPE, "{path} {kind:?}");
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn bug_107_smart_http_serves_only_the_exact_repo_name() -> Result<()> {
        let (_base, _, app) = seeded_app("git-spelling")?;
        let refs = "info/refs?service=git-receive-pack";
        for (repo, want) in [
            ("demo.git", StatusCode::OK),
            ("demo", StatusCode::OK),
            ("DEMO.git", StatusCode::NOT_FOUND),
            ("DEMO", StatusCode::NOT_FOUND),
            ("demo.GIT", StatusCode::NOT_FOUND),
            ("/DEMO.git", StatusCode::NOT_FOUND),
            ("./DEMO.git", StatusCode::NOT_FOUND),
            ("%44EMO.git", StatusCode::NOT_FOUND),
            ("missing.git", StatusCode::NOT_FOUND),
        ] {
            let (s, _, b) = get(&app, &format!("/git/{repo}/{refs}")).await?;
            assert_eq!(s, want, "{repo}: {}", String::from_utf8_lossy(&b));
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bug_2_smart_http_push_updates_pr_head_and_emits_synchronize() -> Result<()> {
        let (_base, work, svc, server) = serve_demo("push").await?;
        push_change(&work, "base")?;
        git(&work, &["checkout", "-q", "-b", "feat/1"])?;
        let first = push_change(&work, "one")?;
        let pr = svc.create_pr("demo", None, "feat/1", "staging", "feat", "", false, "test")?;
        assert_eq!(pr.head_sha, first);

        let second = push_change(&work, "two")?;
        let events = svc.recent_events(Some("demo"), 50)?;
        let sync = events
            .iter()
            .find(|e| e.kind == "pr.synchronize")
            .ok_or_else(|| anyhow::anyhow!("no pr.synchronize after Smart HTTP push"))?;
        assert_eq!(sync.actor, "git-push");
        assert_eq!(sync.data.get("sha").and_then(Value::as_str), Some(second.as_str()));
        assert_eq!(svc.get_pr("demo", pr.number)?.head_sha, second);

        server.abort();
        Ok(())
    }

    fn git_traced(args: &[&str]) -> Result<String> {
        let traces = ["GIT_TRACE_CURL", "GIT_TRACE_CURL_NO_DATA", "GIT_TRACE_PACKET"];
        let mut cmd = std::process::Command::new("git");
        let out = cmd.envs(traces.map(|name| (name, "1"))).args(args).output()?;
        let trace = String::from_utf8_lossy(&out.stderr).into_owned();
        anyhow::ensure!(out.status.success(), "git {args:?}: {trace}");
        Ok(trace)
    }

    fn move_branches(bare: &std::path::Path, tag: &str) -> Result<()> {
        let identity = ["-c", "user.name=Agent", "-c", "user.email=agent@local"];
        for n in 0..30 {
            let message = format!("{tag} {n}");
            let commit = ["commit-tree", "-p", "staging", "-m", &message, "staging^{tree}"];
            let sha = git(bare, &[&identity[..], &commit].concat())?;
            git(bare, &["update-ref", &format!("refs/heads/feat/{n}"), &sha])?;
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bug_64_smart_http_clones_and_fetches_many_branches_with_gzip_and_protocol_v2() -> Result<()> {
        let (base, work, _svc, server) = serve_demo("many-branches").await?;
        let remote = git(&work, &["remote", "get-url", "origin"])?;
        let forge_repo = base.join("forge/demo.git");
        push_change(&work, "base")?;
        for round in ["clone", "fetch"] {
            move_branches(&forge_repo, round)?;
            let format = "--format=%(objectname) %(refname:lstrip=2)";
            let want = git(&forge_repo, &["for-each-ref", format, "refs/heads"])?;
            assert_eq!(want.lines().count(), 31);
            for (version, v2) in [("0", false), ("2", true)] {
                let config = format!("protocol.version={version}");
                let clone = base.join(format!("clone-{version}"));
                let path = clone.to_string_lossy();
                let trace = match round {
                    "clone" => git_traced(&["-c", &config, "clone", &remote, &path])?,
                    _ => git_traced(&["-C", &path, "-c", &config, "fetch", "origin"])?,
                };
                assert!(trace.contains("Content-Encoding: gzip"), "not gzipped: {trace}");
                assert_eq!(trace.contains("Git-Protocol: version=2"), v2, "{trace}");
                assert_eq!(trace.contains("< version 2"), v2, "{trace}");
                git(&clone, &["remote", "set-head", "origin", "--delete"])?;
                let format = "--format=%(objectname) %(refname:lstrip=3)";
                assert_eq!(git(&clone, &["for-each-ref", format, "refs/remotes/origin"])?, want);
            }
        }

        server.abort();
        Ok(())
    }

    fn seed_feature_branch(tag: &str, timeout: std::time::Duration) -> Result<(TempBase, Arc<AnvilService>)> {
        let base = temp_base(tag);
        let (forge, work) = (base.join("forge"), base.join("work"));
        let svc = Arc::new(AnvilService::open_memory(forge.clone())?.with_pr_lock_timeout(timeout));
        svc.create_repo("demo", "staging", "test")?;
        init_work(&work, "staging", &forge.join("demo.git").to_string_lossy())?;
        push_change(&work, "base")?;
        git(&work, &["checkout", "-qb", "feat/1"])?;
        push_change(&work, "feat")?;
        Ok((base, svc))
    }

    #[cfg(unix)]
    fn seed_mergeable_pr(tag: &str, timeout: std::time::Duration) -> Result<(TempBase, Arc<AnvilService>, u64)> {
        let (base, svc) = seed_feature_branch(tag, timeout)?;
        let pr = svc.create_pr("demo", None, "feat/1", "staging", "Lock test", "", false, "test")?;
        Ok((base, svc, pr.number))
    }

    #[cfg(unix)]
    fn write_hook(repo: &std::path::Path, body: &str) -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let hook = repo.join("hooks/pre-receive.chained");
        std::fs::write(&hook, format!("#!/bin/sh\n{body}"))?;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))?;
        Ok(())
    }

    #[cfg(unix)]
    struct Reviewed {
        base: TempBase,
        repo: PathBuf,
        svc: Arc<AnvilService>,
        app: Router,
        uri: String,
        n: u64,
        head: String,
    }

    #[cfg(unix)]
    impl Reviewed {
        fn seed(tag: &str) -> Result<Self> {
            let (base, svc, n) = seed_mergeable_pr(tag, std::time::Duration::from_secs(2))?;
            let (app, _) = build_router(Arc::clone(&svc));
            let head = svc.get_pr("demo", n)?.head_sha;
            let (repo, uri) = (
                base.join("forge/demo.git"),
                format!("/api/v1/repos/demo/prs/{n}/merge-reviewed"),
            );
            Ok(Self {
                base,
                repo,
                svc,
                app,
                uri,
                n,
                head,
            })
        }

        fn staging(&self) -> Option<String> {
            git(&self.repo, &["rev-parse", "--verify", "-q", "refs/heads/staging"]).ok()
        }

        fn pass(&self, sha: &str) -> Result<()> {
            self.svc.set_check("demo", sha, "drover/checks", "pass", "", "test")?;
            Ok(())
        }

        fn hook(&self, body: &str) -> Result<()> {
            write_hook(&self.repo, body)
        }

        async fn post(&self, payload: &Value) -> Result<(StatusCode, Value)> {
            post_json(&self.app, &self.uri, payload).await
        }

        fn assert_unmerged(&self) -> Result<()> {
            let open = self.svc.get_pr("demo", self.n)?;
            assert_eq!(open.state, "open");
            assert!(open.merge_sha.is_none());
            let events = self.svc.recent_events(Some("demo"), 50)?;
            assert!(!events.iter().any(|e| e.kind == "pr.merged"));
            Ok(())
        }
    }

    fn error_text(body: &Value) -> &str {
        body.get("error").and_then(Value::as_str).unwrap_or_default()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reviewed_merge_requires_the_current_checked_head() -> Result<()> {
        let r = Reviewed::seed("reviewed-head")?;
        let before = r.staging();
        r.pass(&r.head)?;
        let moved = push_change(&r.base.join("work"), "second change")?;
        r.pass(&moved)?;
        let (status, body) = r.post(&json!({"expected_head": r.head})).await?;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(error_text(&body).contains("head changed"));
        assert!(body.get("code").is_none());
        assert_eq!(r.staging(), before);
        r.assert_unmerged()?;
        assert_eq!(r.svc.get_pr("demo", r.n)?.head_sha, moved);
        let events = r.svc.recent_events(Some("demo"), 50)?;
        assert!(events
            .iter()
            .any(|e| e.kind == "pr.synchronize" && e.data.get("sha").and_then(Value::as_str) == Some(&moved)));
        let (status, merged) = r.post(&json!({"expected_head": moved, "actor": "drover"})).await?;
        assert_eq!(status, StatusCode::OK, "{merged}");
        assert_eq!(merged.get("head_sha").and_then(Value::as_str), Some(moved.as_str()));
        assert_eq!(merged.get("state").and_then(Value::as_str), Some("merged"));
        assert_eq!(merged.get("merge_sha").and_then(Value::as_str), r.staging().as_deref());
        assert_ne!(r.staging(), before);
        let events = r.svc.recent_events(Some("demo"), 50)?;
        let by_drover = events.iter().filter(|e| e.kind == "pr.merged" && e.actor == "drover");
        assert_eq!(by_drover.count(), 1);
        Ok(())
    }

    #[cfg(unix)]
    async fn reviewed_merge_after_tagging_away(
        name: &str,
        branch: &str,
    ) -> Result<(StatusCode, Option<String>, Option<String>)> {
        let r = Reviewed::seed(name)?;
        let before = r.staging();
        r.pass(&r.head)?;
        let full = format!("refs/heads/{branch}");
        git(&r.repo, &["tag", branch, &full])?;
        git(&r.repo, &["update-ref", "-d", &full])?;

        let (status, body) = r.post(&json!({"expected_head": r.head})).await?;
        assert!(error_text(&body).contains(branch), "{status} {body}");
        r.assert_unmerged()?;
        Ok((status, before, r.staging()))
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reviewed_merge_rejects_a_deleted_head_branch_even_with_a_matching_tag() -> Result<()> {
        let (status, before, after) = reviewed_merge_after_tagging_away("reviewed-deleted", "feat/1").await?;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(before.is_some());
        assert_eq!(after, before);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reviewed_merge_rejects_a_deleted_base_branch_even_with_a_matching_tag() -> Result<()> {
        let (status, _, after) = reviewed_merge_after_tagging_away("reviewed-no-base", "staging").await?;
        assert!(!status.is_success(), "{status}");
        assert!(after.is_none(), "staging branch was recreated: {after:?}");
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reviewed_merge_reports_the_real_push_failure() -> Result<()> {
        let r = Reviewed::seed("reviewed-hook-deny")?;
        r.pass(&r.head)?;
        r.hook("echo 'site policy says no' >&2\nexit 1\n")?;
        let (status, body) = r.post(&json!({"expected_head": r.head})).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        let err = error_text(&body);
        assert!(
            err.contains("site policy says no") && !err.contains("moved or was deleted"),
            "{err}"
        );
        r.assert_unmerged()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reviewed_merge_returns_conflict_when_the_base_moves_at_receive_time() -> Result<()> {
        let r = Reviewed::seed("reviewed-receive-race")?;
        r.pass(&r.head)?;
        r.hook(
            "unset GIT_QUARANTINE_PATH GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES\n\
             git update-ref refs/heads/staging refs/heads/feat/1 || exit 1\n",
        )?;
        let (status, body) = r.post(&json!({"expected_head": r.head})).await?;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(r.staging().as_deref(), Some(r.head.as_str()));
        r.assert_unmerged()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reviewed_merge_marks_only_git_content_conflicts_for_rebase() -> Result<()> {
        let r = Reviewed::seed("reviewed-conflict")?;
        let work = r.base.join("work");
        let head = push_change(&work, "feature")?;
        git(&work, &["checkout", "-qb", "feat/2", "staging"])?;
        push_change(&work, "different base")?;
        let other = r
            .svc
            .create_pr("demo", None, "feat/2", "staging", "other", "", false, "test")?;
        r.svc.merge_pr("demo", other.number, false, "test")?;
        let before = r.staging();
        r.pass(&head)?;
        let (status, body) = r.post(&json!({"expected_head": head})).await?;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body.get("code").and_then(Value::as_str), Some("merge_conflict"));
        assert!(body.to_string().contains("conflicts in f.txt"), "{body}");
        assert_eq!(r.staging(), before);
        assert_eq!(r.svc.get_pr("demo", r.n)?.state, "open");
        Ok(())
    }

    #[cfg(unix)]
    async fn reject_bad_merge_inputs(app: &axum::Router, uri: &str, head: &str) -> Result<()> {
        for payload in [
            json!({}),
            json!({"expected_head": null}),
            json!({"expected_head": head, "allow_main": true}),
        ] {
            let (status, _, _) = send(app, json_request("POST", uri, &payload)?).await?;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        }
        for bad in ["", "abc123", "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz"] {
            let (status, _) = post_json(app, uri, &json!({"expected_head": bad})).await?;
            assert_eq!(status, StatusCode::BAD_REQUEST);
        }
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reviewed_merge_rejects_missing_inputs_drafts_and_missing_checks() -> Result<()> {
        let r = Reviewed::seed("reviewed-preconditions")?;
        let (svc, n, head) = (&r.svc, r.n, r.head.as_str());
        let before = r.staging();
        reject_bad_merge_inputs(&r.app, &r.uri, head).await?;
        let request = json!({"expected_head": head});
        for state in [None, Some("fail")] {
            if let Some(state) = state {
                svc.set_check("demo", head, "drover/checks", state, "", "test")?;
            }
            let (status, body) = r.post(&request).await?;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert!(error_text(&body).contains("drover/checks"));
        }
        r.pass(head)?;
        svc.update_pr("demo", n, None, None, Some(true), None, "test")?;
        assert_eq!(r.post(&request).await?.0, StatusCode::CONFLICT);
        svc.update_pr("demo", n, None, None, Some(false), None, "test")?;
        svc.set_protection("demo", None, Some(&["extra".into()]), None, "test")?;
        let (status, body) = r.post(&request).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(error_text(&body).contains("extra=missing"));
        svc.set_check("demo", head, "extra", "pass", "", "test")?;
        for target in ["main", "master"] {
            let pr = svc.create_pr("demo", None, "feat/1", target, "blocked", "", false, "test")?;
            let prod = format!("/api/v1/repos/demo/prs/{}/merge-reviewed", pr.number);
            let (status, body) = post_json(&r.app, &prod, &request).await?;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert!(error_text(&body).contains("allow_main"));
        }
        assert_eq!(r.staging(), before);
        r.assert_unmerged()
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn http_pr_update_returns_conflict_on_pr_lock_timeout() -> Result<()> {
        use std::time::Duration;

        let (base, svc, pr_number) = seed_mergeable_pr("pr-lock-conflict", Duration::from_millis(80))?;
        let (paused, resume) = (base.join("paused.fifo"), base.join("resume.fifo"));
        let mk = std::process::Command::new("mkfifo").args([&paused, &resume]).output()?;
        anyhow::ensure!(mk.status.success(), "mkfifo failed");
        let pause = format!(
            "printf '1\\n' > '{}'\ncat '{}' > /dev/null\n",
            paused.display(),
            resume.display()
        );
        write_hook(&base.join("forge/demo.git"), &pause)?;

        let (tx, rx) = std::sync::mpsc::channel();
        let paused_reader = std::thread::spawn(move || drop(tx.send(std::fs::read(&paused))));
        let merge_svc = Arc::clone(&svc);
        let merge_task = tokio::task::spawn_blocking(move || merge_svc.merge_pr("demo", pr_number, false, "merger"));
        rx.recv_timeout(Duration::from_secs(30))
            .map_err(|_| anyhow::anyhow!("timed out waiting for pre-receive hook"))??;
        paused_reader.join().map_err(|_| anyhow::anyhow!("reader panicked"))?;

        let (app, _) = build_router(Arc::clone(&svc));
        let uri = format!("/api/v1/repos/demo/prs/{pr_number}");
        let (status, body) = send_json(&app, "PATCH", &uri, &json!({ "draft": true })).await?;
        std::fs::write(&resume, b"go")?;
        let merged = merge_task.await??;

        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(merged.state, "merged");
        Ok(())
    }

    fn sample_import_payload(skip_existing: bool) -> serde_json::Value {
        json!({
            "issues": [{
                "number": 42, "title": "Imported issue", "body": "Original body",
                "state": "closed", "labels": ["bug", "migrated"],
                "created_at": 1_700_000_100, "updated_at": 1_700_000_200, "closed_at": 1_700_000_300,
                "comments": [{ "author": "alice", "body": "first comment", "created_at": 1_700_000_150 }]
            }],
            "prs": [{
                "number": 99, "issue": 42, "head_branch": "feat/42", "base_branch": "staging",
                "title": "Imported PR", "body": "Fixes #42",
                "head_sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "state": "merged", "draft": false, "labels": [],
                "merge_sha": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "created_at": 1_700_000_110, "updated_at": 1_700_000_250, "merged_at": 1_700_000_250,
                "comments": [{ "author": "bob", "body": "lgtm", "created_at": 1_700_000_220 }]
            }],
            "skip_existing": skip_existing,
            "actor": "drover"
        })
    }

    const IMPORT_URI: &str = "/api/v1/repos/demo/import";

    fn import_app(tag: &str) -> Result<(TempBase, Arc<AnvilService>, Router)> {
        let base = temp_base(tag);
        let svc = Arc::new(AnvilService::open_memory(base.join("forge"))?);
        svc.create_repo("demo", "staging", "test")?;
        let (app, _) = build_router(Arc::clone(&svc));
        Ok((base, svc, app))
    }

    fn import_with(mut payload: Value, list: &str, fields: &Value) -> Value {
        let mut item = json!({ "number": 7, "title": "Later item", "created_at": 1, "updated_at": 2 });
        if let (Some(item), Some(fields)) = (item.as_object_mut(), fields.as_object()) {
            if list == "prs" {
                item.extend([
                    ("head_branch".into(), json!("feat/7")),
                    ("base_branch".into(), json!("staging")),
                ]);
            }
            item.extend(fields.clone());
        }
        if let Some(items) = payload.get_mut(list).and_then(Value::as_array_mut) {
            items.push(item);
        }
        payload
    }

    fn import_one(list: &str, fields: &Value) -> Value {
        import_with(json!({ list: [], "skip_existing": true }), list, fields)
    }

    async fn assert_import_refused(app: &Router, payload: &Value, code: StatusCode, want: &str) -> Result<()> {
        let (status, body) = post_json(app, IMPORT_URI, payload).await?;
        assert_eq!(status, code, "{want}: {body}");
        assert!(error_text(&body).contains(want), "{want}: {body}");
        Ok(())
    }

    fn assert_stored(svc: &AnvilService, issues: &[u64], prs: &[u64]) -> Result<()> {
        let stored: Vec<_> = svc.list_issues("demo", false)?.iter().map(|i| i.number).collect();
        assert_eq!(stored, issues);
        let stored: Vec<_> = svc.list_prs("demo", false)?.iter().map(|p| p.number).collect();
        assert_eq!(stored, prs);
        for number in [42, 99] {
            assert_eq!(svc.list_comments("demo", number)?, []);
        }
        Ok(())
    }

    #[tokio::test]
    async fn history_import_preserves_numbers_timestamps_and_skips_existing_idempotently() -> Result<()> {
        let (_base, svc, app) = import_app("history-import")?;
        let payload = sample_import_payload(false);
        let counts = |new: u64, skipped: u64| {
            json!({ "issues_imported": new, "issues_skipped": skipped, "prs_imported": new, "prs_skipped": skipped,
                "comments_imported": new * 2 })
        };
        assert_eq!(post_ok(&app, IMPORT_URI, &payload).await?, counts(1, 0));
        let events = svc.recent_events(Some("demo"), 1)?;
        let event = events.first().map(|e| (e.kind.as_str(), e.actor.as_str(), &e.data));
        assert_eq!(event, Some(("history.imported", "drover", &counts(1, 0))));

        assert_import_refused(&app, &payload, StatusCode::BAD_REQUEST, "already has that number").await?;
        let rerun = post_ok(&app, IMPORT_URI, &sample_import_payload(true)).await?;
        assert_eq!(rerun, counts(0, 1));
        for (list, number) in [("issues", 42), ("prs", 99)] {
            let stored = get_json(&app, &format!("/api/v1/repos/demo/{list}/{number}")).await?;
            let sent = payload.pointer(&format!("/{list}/0")).and_then(Value::as_object);
            for (field, want) in sent.into_iter().flatten().filter(|(field, _)| *field != "comments") {
                assert_eq!(stored.get(field), Some(want), "{list} {field}");
            }
            let comments = get_json(&app, &format!("/api/v1/repos/demo/issues/{number}/comments")).await?;
            assert_eq!(comments.as_array().map(Vec::len), Some(1));
            for field in ["author", "body", "created_at"] {
                let want = payload.pointer(&format!("/{list}/0/comments/0/{field}"));
                assert_eq!(comments.pointer(&format!("/0/{field}")), want, "{list} {field}");
            }
        }
        assert_eq!(svc.create_issue("demo", "Next", "", &[], "test")?.number, 100);
        post_ok(
            &app,
            IMPORT_URI,
            &import_one("issues", &json!({ "number": 2_147_483_647 })),
        )
        .await?;
        assert_eq!(svc.create_issue("demo", "Next", "", &[], "test")?.number, 2_147_483_648);
        Ok(())
    }

    #[tokio::test]
    async fn history_import_stores_nothing_when_a_later_item_is_refused() -> Result<()> {
        let (_base, svc, app) = import_app("history-rollback")?;
        let too_big = 2_147_483_648_u64;
        for (list, fields, want) in [
            ("issues", json!({ "number": 42 }), "#42 is used twice"),
            ("issues", json!({ "number": 99 }), "#99 is used twice"),
            ("prs", json!({ "number": 42 }), "#42 is used twice"),
            ("issues", json!({ "number": 0 }), "number must be"),
            ("issues", json!({ "number": too_big }), "number must be"),
            ("prs", json!({ "number": i64::MAX }), "number must be"),
            ("prs", json!({ "issue": too_big }), "number must be"),
            ("issues", json!({ "title": " " }), "`title` must not be blank"),
            ("issues", json!({ "state": "merged" }), "`state` must be"),
            ("prs", json!({ "state": "done" }), "`state` must be"),
            ("issues", json!({ "closed_at": 9 }), "`closed_at`"),
            ("prs", json!({ "merged_at": 9 }), "`merged_at`"),
            ("prs", json!({ "state": "closed", "merge_sha": "b" }), "`merge_sha`"),
            ("prs", json!({ "head_branch": "-x" }), "invalid branch name"),
            ("prs", json!({ "base_branch": "main^{tree}" }), "invalid branch name"),
        ] {
            for skip_existing in [false, true] {
                let payload = import_with(sample_import_payload(skip_existing), list, &fields);
                assert_import_refused(&app, &payload, StatusCode::BAD_REQUEST, want).await?;
            }
        }
        assert_stored(&svc, &[], &[])?;
        let events = svc.recent_events(None, 50)?;
        assert!(events.iter().all(|e| e.kind != "history.imported"));
        let (status, _) = post_json(&app, "/api/v1/repos/ghost/import", &sample_import_payload(false)).await?;
        assert_eq!(status, StatusCode::NOT_FOUND);
        Ok(())
    }

    #[tokio::test]
    async fn history_import_rolls_back_on_a_number_or_open_pr_that_is_taken() -> Result<()> {
        let (_base, svc, app) = import_app("history-taken")?;
        let (issue, pr) = (json!({ "number": 1 }), json!({ "number": 2, "state": "OPEN" }));
        post_ok(&app, IMPORT_URI, &import_one("issues", &issue)).await?;
        post_ok(&app, IMPORT_URI, &import_one("prs", &pr)).await?;
        for (list, fields, code, want) in [
            ("prs", issue, StatusCode::BAD_REQUEST, "an issue already"),
            ("issues", pr.clone(), StatusCode::BAD_REQUEST, "a PR already"),
            ("prs", json!({}), StatusCode::CONFLICT, "PR demo #2 is already open"),
        ] {
            let payload = import_with(sample_import_payload(true), list, &fields);
            assert_import_refused(&app, &payload, code, want).await?;
            assert_stored(&svc, &[1], &[2])?;
        }
        let first = import_one("prs", &json!({ "base_branch": "main" }));
        let pair = import_with(first, "prs", &json!({ "number": 8, "base_branch": "main" }));
        assert_import_refused(&app, &pair, StatusCode::CONFLICT, "already open").await?;
        assert_stored(&svc, &[1], &[2])?;
        for fields in [
            pr,
            json!({ "state": "closed" }),
            json!({ "number": 8, "base_branch": "main" }),
        ] {
            post_ok(&app, IMPORT_URI, &import_one("prs", &fields)).await?;
        }
        assert_stored(&svc, &[1], &[8, 7, 2])
    }

    #[tokio::test]
    async fn history_import_of_an_open_pr_keeps_its_timestamps_when_listed() -> Result<()> {
        let (base, svc, app) = import_app("history-open-head")?;
        let work = base.join("work");
        init_work(&work, "feat/7", &base.join("forge/demo.git").to_string_lossy())?;
        let live = push_change(&work, "one")?;
        let short: String = live.chars().take(8).collect();
        let (old, upper) = ("AB".repeat(20), live.to_uppercase());
        let sent = [
            (json!({}), &live),
            (json!({ "head_sha": upper }), &live),
            (json!({ "head_sha": live, "state": "OPEN" }), &live),
            (json!({ "head_sha": short }), &live),
            (json!({ "head_sha": old }), &live),
            (json!({ "head_sha": old, "state": "closed" }), &old.to_lowercase()),
            (json!({ "head_sha": old, "head_branch": "gone" }), &old.to_lowercase()),
        ];
        let mut payload = json!({ "prs": [] });
        for (number, (fields, _)) in (10..).zip(&sent) {
            let own = json!({ "number": number, "base_branch": format!("base-{number}"), "updated_at": 1_700_000_001 });
            payload = import_with(payload, "prs", &own);
            let item = payload.pointer_mut(&format!("/prs/{}", number - 10));
            if let (Some(item), Some(fields)) = (item.and_then(Value::as_object_mut), fields.as_object()) {
                item.extend(fields.clone());
            }
        }
        post_ok(&app, IMPORT_URI, &payload).await?;
        for _ in 0..2 {
            let listed = svc.list_prs("demo", false)?;
            assert_eq!(listed.len(), sent.len());
            for (pr, (fields, want)) in listed.iter().rev().zip(&sent) {
                assert_eq!((pr.updated_at, &pr.head_sha), (1_700_000_001, *want), "{fields}");
            }
        }
        assert_eq!(svc.get_pr("demo", 10)?.updated_at, 1_700_000_001);
        let events = svc.recent_events(Some("demo"), 50)?;
        assert!(events.iter().all(|e| e.kind != "pr.synchronize"), "{events:?}");
        Ok(())
    }

    #[tokio::test]
    async fn history_import_lists_comments_oldest_first() -> Result<()> {
        let (_base, svc, app) = import_app("history-comment-order")?;
        let comment = |body: &str, at: i64| json!({ "author": "a", "body": body, "created_at": at });
        let comments = [comment("c", 20), comment("a", 10), comment("d", 20), comment("b", 15)];
        for (list, number) in [("issues", 7), ("prs", 8)] {
            let payload = import_one(list, &json!({ "number": number, "comments": comments }));
            post_ok(&app, IMPORT_URI, &payload).await?;
            let stored = svc.list_comments("demo", number)?;
            let bodies: Vec<_> = stored.iter().map(|c| c.body.as_str()).collect();
            assert_eq!(bodies, ["a", "b", "c", "d"], "{list}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn history_import_takes_over_2_mb_up_to_the_configured_limit() -> Result<()> {
        let (_base, svc, app) = import_app("history-large")?;
        let body = "x".repeat(3 * 1024 * 1024);
        let payload = import_one("issues", &json!({ "body": body }));
        let (small, _) = router_with_import_limit(Arc::clone(&svc), Some(NonZeroUsize::MIN));
        for (app, uri) in [(&small, IMPORT_URI), (&app, "/api/v1/repos/demo/issues")] {
            let (status, _, _) = send(app, json_request("POST", uri, &payload)?).await?;
            assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{uri}");
        }
        assert_stored(&svc, &[], &[])?;
        post_ok(&app, IMPORT_URI, &payload).await?;
        assert_eq!(svc.get_issue("demo", 7)?.body.len(), body.len());
        Ok(())
    }
}
