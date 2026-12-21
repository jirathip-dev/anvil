#![allow(
    clippy::print_stderr,
    reason = "daemon prints listening address and startup warnings to stderr"
)]

pub mod api;
mod browse;
pub mod git_http;
pub mod mcp;
mod ui;

use anvil_core::AnvilService;
use anyhow::Result;
use api::AppState;
use axum::Router;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::broadcast;

pub fn build_router(service: Arc<AnvilService>) -> (Router, broadcast::Sender<()>) {
    let (events_tx, _) = broadcast::channel(64);
    let state = AppState {
        service,
        events_tx: events_tx.clone(),
    };
    let router = Router::new()
        .merge(api::router())
        .merge(browse::router())
        .merge(git_http::router())
        .merge(mcp::router())
        .with_state(state);
    (router, events_tx)
}

/// Serve the API, git and MCP routes; with `ui_dir`, also serve the SPA from it (see [`ui`]).
pub async fn serve(service: Arc<AnvilService>, bind: &str, ui_dir: Option<PathBuf>) -> Result<()> {
    let (router, _) = build_router(service);
    let router = match &ui_dir {
        Some(dir) => {
            anyhow::ensure!(dir.is_dir(), "--ui-dir {} is not a directory", dir.display());
            ui::attach(router, dir.clone())
        }
        None => router,
    };
    let addr: SocketAddr = bind.parse()?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    eprintln!("anvil listening on http://{addr}");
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
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use serde_json::{json, Value};
    use tower::ServiceExt;

    #[tokio::test]
    async fn api_and_mcp_bearer_auth_work() -> Result<()> {
        let dir = std::env::temp_dir().join("anvil-srv-test");
        let svc = Arc::new(AnvilService::open_memory(dir)?);
        let token = svc.create_agent_key("t3-code")?;
        let (app, _) = build_router(Arc::clone(&svc));

        let health = app
            .clone()
            .oneshot(Request::builder().uri("/api/v1/health").body(Body::empty())?)
            .await?;
        assert_eq!(health.status(), StatusCode::OK);

        let payload = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/list",
            "params": {}
        });

        let unauth = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header("content-type", "application/json")
                    .body(Body::from(payload.to_string()))?,
            )
            .await?;
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        let authed = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/mcp")
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {token}"))
                    .body(Body::from(payload.to_string()))?,
            )
            .await?;
        assert_eq!(authed.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(authed.into_body(), 1024 * 64).await?;
        let body: Value = serde_json::from_slice(&bytes)?;
        let tools = body
            .pointer("/result/tools")
            .unwrap_or(&Value::Null)
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("expected tools array"))?;
        assert_eq!(tools.len(), 15);
        Ok(())
    }

    async fn get(app: &Router, uri: &str) -> Result<(StatusCode, axum::http::HeaderMap, Vec<u8>)> {
        let resp = app
            .clone()
            .oneshot(Request::builder().uri(uri).body(Body::empty())?)
            .await?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024).await?;
        Ok((status, headers, bytes.to_vec()))
    }

    static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    fn unique_dir(tag: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("anvil-srv-{tag}-{}-{n}", std::process::id()));
        drop(std::fs::remove_dir_all(&dir));
        dir
    }

    /// `demo` repo with `main` (README.md, src/a.rs) and `drover/issue-3` one commit ahead.
    fn seeded_app(tag: &str) -> Result<(PathBuf, Router)> {
        let (base, svc) = seeded_service(tag)?;
        let (app, _) = build_router(svc);
        Ok((base, app))
    }

    /// The service behind [`seeded_app`], for tests that also call it directly.
    fn seeded_service(tag: &str) -> Result<(PathBuf, Arc<AnvilService>)> {
        let base = unique_dir(tag);
        let forge = base.join("forge");
        let work = base.join("work");
        let svc = Arc::new(AnvilService::open_memory(forge.clone())?);
        svc.create_repo("demo", "main", "test")?;
        std::fs::create_dir_all(work.join("src"))?;
        git(&work, &["init", "-b", "main"])?;
        git(&work, &["config", "user.name", "t"])?;
        git(&work, &["config", "user.email", "t@local"])?;
        std::fs::write(work.join("README.md"), "# hi\n")?;
        std::fs::write(work.join("src/a.rs"), "a\n")?;
        git(&work, &["add", "."])?;
        git(&work, &["commit", "-m", "init"])?;
        git(&work, &["checkout", "-b", "drover/issue-3"])?;
        std::fs::write(work.join("src/a.rs"), "a\nb\n")?;
        git(&work, &["commit", "-am", "more"])?;
        git(
            &work,
            &[
                "push",
                &forge.join("demo.git").to_string_lossy(),
                "main",
                "drover/issue-3",
            ],
        )?;
        Ok((base, svc))
    }

    async fn get_json(app: &Router, uri: &str) -> Result<Value> {
        let (s, _, b) = get(app, uri).await?;
        anyhow::ensure!(s == StatusCode::OK, "{uri}: {s} {}", String::from_utf8_lossy(&b));
        Ok(serde_json::from_slice(&b)?)
    }

    #[tokio::test]
    async fn browse_branches_tree_blob_over_http() -> Result<()> {
        let (base, app) = seeded_app("browse-tree")?;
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
        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[tokio::test]
    async fn browse_commits_commit_compare_over_http() -> Result<()> {
        let (base, app) = seeded_app("browse-log")?;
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
        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[tokio::test]
    async fn repo_stats_over_http_default_ref_and_cache() -> Result<()> {
        let (base, app) = seeded_app("stats")?;
        let s = get_json(&app, "/api/v1/repos/demo/stats").await?;
        assert_eq!(s.pointer("/ref"), Some(&json!("main")));
        assert_eq!(s.pointer("/cached"), Some(&json!(false)));
        assert_eq!(s.pointer("/loc/prod_loc"), Some(&json!(1)));
        assert_eq!(s.pointer("/loc/docs_loc"), Some(&json!(1)));
        // README.md and src/a.rs tie at one line each, so the order falls back to the language name.
        assert_eq!(s.pointer("/languages/1/language"), Some(&json!("Rust")));
        assert_eq!(s.pointer("/largest_files/0/path"), Some(&json!("src/a.rs")));
        assert_eq!(s.pointer("/checks/state"), Some(&json!("none")));
        let again = get_json(&app, "/api/v1/repos/demo/stats/main").await?;
        assert_eq!(again.pointer("/cached"), Some(&json!(true)));
        assert_eq!(again.pointer("/commit"), s.pointer("/commit"));
        let branch = get_json(&app, "/api/v1/repos/demo/stats/drover/issue-3").await?;
        assert_eq!(branch.pointer("/ref"), Some(&json!("drover/issue-3")));
        assert_eq!(branch.pointer("/loc/prod_loc"), Some(&json!(2)));
        let (missing, _, _) = get(&app, "/api/v1/repos/demo/stats/nope").await?;
        assert_eq!(missing, StatusCode::NOT_FOUND);
        let (no_repo, _, _) = get(&app, "/api/v1/repos/ghost/stats").await?;
        assert_eq!(no_repo, StatusCode::NOT_FOUND);
        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[tokio::test]
    async fn browse_errors_map_to_status_codes() -> Result<()> {
        let (base, app) = seeded_app("browse-err")?;
        for (uri, want) in [
            ("/api/v1/repos/demo/tree/main/nope", StatusCode::NOT_FOUND),
            ("/api/v1/repos/nope/branches", StatusCode::NOT_FOUND),
            ("/api/v1/repos/demo/tree/main/%2e%2e/x", StatusCode::BAD_REQUEST),
            ("/api/v1/repos/demo/commit/--all", StatusCode::BAD_REQUEST),
            ("/api/v1/repos/demo/compare/main", StatusCode::BAD_REQUEST),
            ("/api/v1/repos/..%2Fetc/branches", StatusCode::BAD_REQUEST),
        ] {
            let (s, _, _) = get(&app, uri).await?;
            assert_eq!(s, want, "{uri}");
        }
        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[tokio::test]
    async fn ui_dir_serves_assets_with_spa_fallback() -> Result<()> {
        let base = unique_dir("ui");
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
        assert_eq!(
            h.get("content-type").and_then(|v| v.to_str().ok()),
            Some("text/javascript; charset=utf-8")
        );
        assert_eq!(
            h.get("cache-control").and_then(|v| v.to_str().ok()),
            Some("public, max-age=0, must-revalidate")
        );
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
            assert_eq!(
                h.get("cache-control").and_then(|v| v.to_str().ok()),
                Some("public, max-age=0, must-revalidate")
            );
            assert!(h.get("etag").is_some(), "expected ETag header on SPA route {spa}");
        }

        let (s, _, _) = get(&app, "/api/v1/health").await?;
        assert_eq!(s, StatusCode::OK);
        let (s, _, b) = get(&app, "/api/v1/nope").await?;
        assert_eq!(s, StatusCode::NOT_FOUND);
        assert!(!b.starts_with(b"<!doctype html>"));
        let (s, _, _) = get(&app, "/git").await?;
        assert_eq!(s, StatusCode::NOT_FOUND);
        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    async fn get_with_if_none_match(
        app: &Router,
        method: &str,
        uri: &str,
        if_none_match: Option<&str>,
    ) -> Result<(StatusCode, axum::http::HeaderMap, Vec<u8>)> {
        let mut req = Request::builder().method(method).uri(uri);
        if let Some(tag) = if_none_match {
            req = req.header("if-none-match", tag);
        }
        let resp = app.clone().oneshot(req.body(Body::empty())?).await?;
        let status = resp.status();
        let headers = resp.headers().clone();
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024).await?;
        Ok((status, headers, bytes.to_vec()))
    }

    #[tokio::test]
    async fn ui_assets_support_etag_conditional_304() -> Result<()> {
        let base = unique_dir("ui-etag");
        let ui_dir = base.join("ui");
        std::fs::create_dir_all(ui_dir.join("@"))?;
        std::fs::write(ui_dir.join("index.html"), "<!doctype html><div id=app>v1</div>")?;
        std::fs::write(ui_dir.join("@/bundle.js"), "console.log(1)")?;
        let svc = Arc::new(AnvilService::open_memory(base.join("forge"))?);
        let (app, _) = build_router(svc);
        let app = ui::attach(app, ui_dir);

        let (s, h, b) = get_with_if_none_match(&app, "GET", "/@/bundle.js", None).await?;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(b, b"console.log(1)");
        assert_eq!(
            h.get("cache-control").and_then(|v| v.to_str().ok()),
            Some("public, max-age=0, must-revalidate")
        );
        let etag = h
            .get("etag")
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| anyhow::anyhow!("missing ETag on /@/bundle.js"))?
            .to_string();

        for header_val in [etag.clone(), format!("W/{etag}"), format!("\"old\", {etag}")] {
            let (s, h, b) = get_with_if_none_match(&app, "GET", "/@/bundle.js", Some(&header_val)).await?;
            assert_eq!(s, StatusCode::NOT_MODIFIED, "{header_val}");
            assert!(b.is_empty(), "304 body must be empty for {header_val}");
            assert_eq!(h.get("etag").and_then(|v| v.to_str().ok()), Some(etag.as_str()));
            assert_eq!(
                h.get("cache-control").and_then(|v| v.to_str().ok()),
                Some("public, max-age=0, must-revalidate")
            );
        }

        let (s, _, b) = get_with_if_none_match(&app, "HEAD", "/@/bundle.js", Some(&etag)).await?;
        assert_eq!(s, StatusCode::NOT_MODIFIED);
        assert_eq!(b, b"");
        let (s, h, b) = get_with_if_none_match(&app, "HEAD", "/@/bundle.js", Some("\"stale\"")).await?;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(b, b"");
        assert_eq!(h.get("content-length").and_then(|v| v.to_str().ok()), Some("14"));

        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[tokio::test]
    async fn ui_etag_invalidates_on_change_and_covers_spa_shell() -> Result<()> {
        let base = unique_dir("ui-etag-bust");
        let ui_dir = base.join("ui");
        std::fs::create_dir_all(ui_dir.join("@"))?;
        std::fs::write(ui_dir.join("index.html"), "<!doctype html><div id=app>v1</div>")?;
        std::fs::write(ui_dir.join("@/bundle.js"), "console.log(1)")?;
        let svc = Arc::new(AnvilService::open_memory(base.join("forge"))?);
        let (app, _) = build_router(svc);
        let app = ui::attach(app, ui_dir.clone());

        let (s, h, b) = get_with_if_none_match(&app, "GET", "/@/bundle.js", Some("\"stale\"")).await?;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(b, b"console.log(1)");
        let etag = h
            .get("etag")
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| anyhow::anyhow!("missing ETag"))?
            .to_string();

        // Changing asset content (even with identical byte length) invalidates the ETag immediately.
        std::fs::write(ui_dir.join("@/bundle.js"), "console.log(2)")?;
        let (s, h, b) = get_with_if_none_match(&app, "GET", "/@/bundle.js", Some(&etag)).await?;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(b, b"console.log(2)");
        assert_ne!(h.get("etag").and_then(|v| v.to_str().ok()), Some(etag.as_str()));

        // HTML shell & SPA fallback routes also return ETag and 304 on match.
        let (s, h, b) = get_with_if_none_match(&app, "GET", "/demo/pulls/3", None).await?;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(b, b"<!doctype html><div id=app>v1</div>");
        let html_etag = h
            .get("etag")
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| anyhow::anyhow!("missing ETag on SPA shell"))?
            .to_string();
        let (s, _, b) = get_with_if_none_match(&app, "GET", "/", Some(&html_etag)).await?;
        assert_eq!(s, StatusCode::NOT_MODIFIED);
        assert_eq!(b, b"");

        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[tokio::test]
    async fn ui_etag_does_not_split_quoted_commas_into_wildcard() -> Result<()> {
        let base = unique_dir("ui-etag-quoted-comma");
        let ui_dir = base.join("ui");
        std::fs::create_dir_all(ui_dir.join("@"))?;
        std::fs::write(ui_dir.join("index.html"), "<!doctype html><div id=app>v1</div>")?;
        std::fs::write(ui_dir.join("@/bundle.js"), "console.log(1)")?;
        let svc = Arc::new(AnvilService::open_memory(base.join("forge"))?);
        let (app, _) = build_router(svc);
        let app = ui::attach(app, ui_dir);

        let (s, h, b) = get_with_if_none_match(&app, "GET", "/@/bundle.js", Some("\"a,*,b\"")).await?;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(b, b"console.log(1)");
        let etag = h
            .get("etag")
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| anyhow::anyhow!("missing ETag"))?
            .to_string();

        let (s, _, b) =
            get_with_if_none_match(&app, "GET", "/@/bundle.js", Some(&format!("\"a,*,b\", {etag}"))).await?;
        assert_eq!(s, StatusCode::NOT_MODIFIED);
        assert_eq!(b, b"");

        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    async fn post_json(app: &axum::Router, uri: &str, payload: &Value) -> Result<(StatusCode, Value)> {
        send_json(app, "POST", uri, payload).await
    }

    async fn send_json(app: &axum::Router, method: &str, uri: &str, payload: &Value) -> Result<(StatusCode, Value)> {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(Body::from(payload.to_string()))?,
            )
            .await?;
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 64).await?;
        Ok((status, serde_json::from_slice(&bytes)?))
    }

    #[tokio::test]
    async fn rest_pr_create_persists_issue_link() -> Result<()> {
        let base = std::env::temp_dir().join(format!("anvil-srv-pr-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&base));
        let forge_dir = base.join("forge");
        let work = base.join("work");
        let svc = Arc::new(AnvilService::open_memory(forge_dir.clone())?);
        svc.create_repo("demo", "staging", "test")?;
        std::fs::create_dir_all(&work)?;
        let origin = forge_dir.join("demo.git").to_string_lossy().into_owned();
        for args in [
            &["init", "-q", "-b", "staging"][..],
            &["config", "user.name", "t"],
            &["config", "user.email", "t@local"],
            &["remote", "add", "origin", &origin],
        ] {
            git(&work, args)?;
        }
        push_change(&work, "base")?;
        git(&work, &["checkout", "-q", "-b", "feat/1"])?;
        push_change(&work, "one")?;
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
            let (status, pr) = post_json(&app, "/api/v1/repos/demo/prs", &payload).await?;
            assert_eq!(status, StatusCode::OK, "{pr}");
            assert_eq!(pr.get("issue").and_then(Value::as_u64), want);
            let number = pr
                .get("number")
                .and_then(Value::as_u64)
                .ok_or_else(|| anyhow::anyhow!("expected PR number"))?;
            assert_eq!(svc.get_pr("demo", number)?.issue, want);
        }

        let (status, err) = post_json(&app, "/api/v1/repos/demo/prs", &pr_payload(json!({ "issue": 999 }))).await?;
        assert!(
            !status.is_success(),
            "nonexistent explicit issue must be rejected: {err}"
        );
        assert!(err.to_string().contains("#999 not found"), "{err}");

        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[tokio::test]
    async fn rest_pr_update_edits_title_and_body() -> Result<()> {
        let (base, svc) = seeded_service("pr-update")?;
        let (app, _) = build_router(Arc::clone(&svc));
        let (s, pr) = post_json(
            &app,
            "/api/v1/repos/demo/prs",
            &json!({ "head_branch": "drover/issue-3", "base_branch": "main", "title": "b", "body": "Fixes #3" }),
        )
        .await?;
        assert_eq!(s, StatusCode::OK, "{pr}");
        let n = pr.get("number").and_then(Value::as_u64).unwrap_or_default();
        let uri = format!("/api/v1/repos/demo/prs/{n}");

        let body = "## For humans\n\nAdds b.\n";
        let (s, edited) = send_json(&app, "PATCH", &uri, &json!({ "body": body })).await?;
        assert_eq!(s, StatusCode::OK, "{edited}");
        assert_eq!(edited.get("body"), Some(&json!(body)));
        assert_eq!(edited.get("title"), Some(&json!("b")));

        let (s, retitled) = send_json(&app, "PATCH", &uri, &json!({ "title": "Add b", "actor": "lane" })).await?;
        assert_eq!(s, StatusCode::OK, "{retitled}");
        assert_eq!(retitled.get("title"), Some(&json!("Add b")));
        assert_eq!(retitled.get("body"), Some(&json!(body)));
        assert_eq!(get_json(&app, &uri).await?.get("title"), Some(&json!("Add b")));

        let (s, e) = send_json(&app, "PATCH", &uri, &json!({})).await?;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{e}");
        for missing in ["/api/v1/repos/demo/prs/999", "/api/v1/repos/nope/prs/1"] {
            let (s, e) = send_json(&app, "PATCH", missing, &json!({ "body": "x" })).await?;
            assert_eq!(s, StatusCode::NOT_FOUND, "{missing}: {e}");
        }

        // The MCP tool edits the same record and reports a bad call as a tool error.
        let call = |args: Value| mcp::RpcRequest {
            jsonrpc: Some("2.0".into()),
            id: Some(json!(1)),
            method: "tools/call".into(),
            params: json!({ "name": "anvil_pr_update", "arguments": args }),
        };
        let resp = mcp::handle_request(
            &svc,
            "agent",
            &call(json!({ "repo": "demo", "number": n, "body": "via mcp" })),
        )
        .and_then(|r| r.result)
        .ok_or_else(|| anyhow::anyhow!("expected an MCP result"))?;
        assert_eq!(resp.get("isError"), Some(&json!(false)), "{resp}");
        assert_eq!(svc.get_pr("demo", n)?.body, "via mcp");
        assert_eq!(svc.get_pr("demo", n)?.title, "Add b");
        for bad in [
            json!({ "repo": "demo", "number": n }),
            json!({ "repo": "demo", "number": 999, "title": "x" }),
        ] {
            let resp = mcp::handle_request(&svc, "agent", &call(bad.clone()))
                .and_then(|r| r.result)
                .ok_or_else(|| anyhow::anyhow!("expected an MCP result"))?;
            assert_eq!(resp.get("isError"), Some(&json!(true)), "{bad} -> {resp}");
        }

        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[tokio::test]
    async fn search_api_over_http() -> Result<()> {
        let (base, app) = seeded_app("search")?;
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
        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[tokio::test]
    async fn pr_line_comments_over_http() -> Result<()> {
        let (base, app) = seeded_app("pr-comments")?;
        let (s, pr) = post_json(
            &app,
            "/api/v1/repos/demo/prs",
            &json!({ "head_branch": "drover/issue-3", "base_branch": "main", "title": "b" }),
        )
        .await?;
        assert_eq!(s, StatusCode::OK, "{pr}");
        let n = pr.get("number").and_then(Value::as_u64).unwrap_or_default();
        let uri = format!("/api/v1/repos/demo/prs/{n}/comments");

        let (s, general) = post_json(&app, &uri, &json!({ "author": "a", "body": "overall fine" })).await?;
        assert_eq!(s, StatusCode::OK, "{general}");
        assert!(general.get("file_path").is_none(), "{general}");
        let (s, inline) = post_json(
            &app,
            &uri,
            &json!({ "author": "b", "body": "why b?", "file_path": "src/a.rs", "line": 2, "side": "new" }),
        )
        .await?;
        assert_eq!(s, StatusCode::OK, "{inline}");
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
        let (s, _, _) = get(&app, "/api/v1/repos/demo/prs/999/comments").await?;
        assert_eq!(s, StatusCode::NOT_FOUND);
        // An anchor outside the diff is still the caller's mistake: 400.
        let (s, e) = post_json(&app, &uri, &json!({ "body": "x", "file_path": "nope.rs", "line": 1 })).await?;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{e}");
        let (s, _, _) = get(&app, "/api/v1/repos/nope/prs/1/comments").await?;
        assert_eq!(s, StatusCode::NOT_FOUND);
        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    fn git(dir: &std::path::Path, args: &[&str]) -> Result<String> {
        let out = std::process::Command::new("git").current_dir(dir).args(args).output()?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        anyhow::ensure!(out.status.success(), "git {args:?}: {stderr}");
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    /// Write `content`, commit, push over the configured remote, and return the pushed sha.
    fn push_change(work: &std::path::Path, content: &str) -> Result<String> {
        std::fs::write(work.join("f.txt"), content)?;
        for args in [
            &["add", "-A"][..],
            &["commit", "-qm", content],
            &["push", "-q", "-u", "origin", "HEAD"],
        ] {
            git(work, args)?;
        }
        git(work, &["rev-parse", "HEAD"])
    }

    type Served = (
        std::path::PathBuf,
        std::path::PathBuf,
        Arc<AnvilService>,
        tokio::task::JoinHandle<std::io::Result<()>>,
    );

    /// Serve a fresh `demo` repo (default `staging`) over HTTP and return (base dir, work clone with `origin`
    /// pointing at Smart HTTP, service, server task).
    async fn serve_demo(tag: &str) -> Result<Served> {
        let base = std::env::temp_dir().join(format!("anvil-srv-{tag}-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&base));
        let work = base.join("work");
        let svc = Arc::new(AnvilService::open_memory(base.join("forge"))?);
        svc.create_repo("demo", "staging", "test")?;
        let (app, _) = build_router(Arc::clone(&svc));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let remote = format!("http://{}/git/demo.git", listener.local_addr()?);
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        std::fs::create_dir_all(&work)?;
        for args in [
            &["init", "-q", "-b", "staging"][..],
            &["config", "user.name", "t"],
            &["config", "user.email", "t@local"],
            &["remote", "add", "origin", &remote],
        ] {
            git(&work, args)?;
        }
        Ok((base, work, svc, server))
    }

    /// Run `git` and return whether it succeeded plus its stderr, without failing on a rejected push.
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
        let (base, work, svc, server) = serve_demo("protect").await?;
        let seeded = push_change(&work, "base")?;
        let direct = push_change_try(&work, "direct")?;
        assert!(!direct.0 && direct.1.contains("direct push"), "{}", direct.1);
        git(&work, &["reset", "-q", "--hard", &seeded])?;
        git(&work, &["commit", "-q", "--amend", "-m", "rewritten"])?;
        let force = git_try(&work, &["push", "-q", "--force", "origin", "staging"])?;
        assert!(!force.0 && force.1.contains("force-push"), "{}", force.1);
        assert_eq!(
            svc.get_protection("demo")?.protected_branches,
            ["main", "master", "staging"]
        );

        // Feature branches go through; the owner token works as a push option over HTTP.
        git(&work, &["checkout", "-q", "-b", "drover/issue-9"])?;
        push_change(&work, "feature")?;
        let token = svc.rotate_owner_token("demo", "test")?;
        let opt = format!("anvil-owner-token={token}");
        let promoted = git_try(&work, &["push", "-q", "-o", &opt, "origin", "+HEAD:staging"])?;
        assert!(!promoted.0 && promoted.1.contains("force-push"), "{}", promoted.1);
        git(&work, &["reset", "-q", "--hard", &seeded])?;
        std::fs::write(work.join("f.txt"), "hotfix")?;
        git(&work, &["commit", "-qam", "hotfix"])?;
        let hotfix = git_try(&work, &["push", "-q", "-o", &opt, "origin", "HEAD:staging"])?;
        assert!(hotfix.0, "{}", hotfix.1);

        // Enabling reject_co_authored_by rejects AI trailers on feature pushes over Smart HTTP.
        svc.set_protection("demo", None, None, Some(true), "test")?;
        git(&work, &["checkout", "-q", "-b", "drover/issue-37"])?;
        std::fs::write(work.join("f.txt"), "ai")?;
        git(
            &work,
            &[
                "commit",
                "-qam",
                "feat\n\nCo-Authored-By: Claude <noreply@anthropic.com>",
            ],
        )?;
        let ai_push = git_try(&work, &["push", "-q", "origin", "HEAD"])?;
        assert!(!ai_push.0 && ai_push.1.contains("AI Co-Authored-By"), "{}", ai_push.1);

        server.abort();
        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    fn push_change_try(work: &std::path::Path, content: &str) -> Result<(bool, String)> {
        std::fs::write(work.join("f.txt"), content)?;
        git(work, &["commit", "-qam", content])?;
        git_try(work, &["push", "-q", "origin", "HEAD"])
    }

    #[tokio::test]
    async fn protection_api_reads_and_patches_settings() -> Result<()> {
        let base = std::env::temp_dir().join(format!("anvil-srv-protect-api-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&base));
        let svc = Arc::new(AnvilService::open_memory(base.join("forge"))?);
        svc.create_repo("demo", "staging", "test")?;
        let (app, _) = build_router(Arc::clone(&svc));
        let request = |method: &str, payload: Option<Value>| {
            Request::builder()
                .method(method)
                .uri("/api/v1/repos/demo/protection")
                .header("content-type", "application/json")
                .body(payload.map_or_else(Body::empty, |p| Body::from(p.to_string())))
        };

        let resp = app.clone().oneshot(request("GET", None)?).await?;
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 64).await?;
        let got: Value = serde_json::from_slice(&bytes)?;
        assert_eq!(got.get("require_checks"), Some(&json!([])));
        assert_eq!(got.get("reject_co_authored_by"), Some(&json!(false)));

        let patch = json!({ "require_checks": ["gatekeeper"], "reject_co_authored_by": true });
        let resp = app.clone().oneshot(request("PATCH", Some(patch))?).await?;
        assert_eq!(resp.status(), StatusCode::OK);
        let stored = svc.get_protection("demo")?;
        assert_eq!(stored.require_checks, ["gatekeeper"]);
        assert_eq!(stored.protected_branches, ["main", "master", "staging"]);
        assert!(stored.reject_co_authored_by);

        // Patching another field keeps reject_co_authored_by enabled until explicitly toggled off.
        let resp = app
            .clone()
            .oneshot(request("PATCH", Some(json!({ "require_checks": [] })))?)
            .await?;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(svc.get_protection("demo")?.reject_co_authored_by);
        let resp = app
            .clone()
            .oneshot(request("PATCH", Some(json!({ "reject_co_authored_by": false })))?)
            .await?;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(!svc.get_protection("demo")?.reject_co_authored_by);

        let bad = json!({ "protected_branches": ["$(touch pwned)"] });
        let resp = app.clone().oneshot(request("PATCH", Some(bad))?).await?;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        for (method, payload) in [("GET", None), ("PATCH", Some(json!({ "require_checks": [] })))] {
            let req = Request::builder()
                .method(method)
                .uri("/api/v1/repos/missing/protection")
                .header("content-type", "application/json")
                .body(payload.map_or_else(Body::empty, |p: Value| Body::from(p.to_string())))?;
            assert_eq!(
                app.clone().oneshot(req).await?.status(),
                StatusCode::NOT_FOUND,
                "{method}"
            );
        }

        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn smart_http_push_updates_pr_head_and_emits_synchronize() -> Result<()> {
        let (base, work, svc, server) = serve_demo("push").await?;
        push_change(&work, "base")?;
        git(&work, &["checkout", "-q", "-b", "feat/1"])?;
        let first = push_change(&work, "one")?;
        let pr = svc.create_pr("demo", None, "feat/1", "staging", "feat", "", "test")?;
        assert_eq!(pr.head_sha, first);

        // The Smart HTTP push itself (before any PR read) fires pr.synchronize at the new tip.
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
        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }
}
