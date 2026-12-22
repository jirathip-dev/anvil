#![allow(
    clippy::print_stderr,
    reason = "daemon prints listening address and startup warnings to stderr"
)]

mod api;
mod browse;
mod git_http;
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

pub(crate) fn build_router(service: Arc<AnvilService>) -> (Router, broadcast::Sender<()>) {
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
    async fn rest_endpoints_ignore_unrelated_fields() -> Result<()> {
        let (base, svc) = seeded_service("ignored-fields")?;
        let (app, _) = build_router(Arc::clone(&svc));
        let issue = svc.create_issue("demo", "Old issue", "", &[], "test")?;
        let pr = svc.create_pr("demo", None, "drover/issue-3", "main", "Old PR", "", false, "test")?;

        let (s, updated_pr) = send_json(
            &app,
            "PATCH",
            &format!("/api/v1/repos/demo/prs/{}", pr.number),
            &json!({ "title": "new", "labels": [{ "name": "bug" }], "state": 123 }),
        )
        .await?;
        assert_eq!(s, StatusCode::OK, "{updated_pr}");
        assert_eq!(updated_pr.get("title"), Some(&json!("new")));

        let (s, updated_issue) = send_json(
            &app,
            "PATCH",
            &format!("/api/v1/repos/demo/issues/{}", issue.number),
            &json!({ "title": "new", "draft": "yes" }),
        )
        .await?;
        assert_eq!(s, StatusCode::OK, "{updated_issue}");
        assert_eq!(updated_issue.get("title"), Some(&json!("new")));

        let (s, comment) = post_json(
            &app,
            &format!("/api/v1/repos/demo/issues/{}/comments", issue.number),
            &json!({ "body": "ok", "line": "12", "file_path": 99, "side": true }),
        )
        .await?;
        assert_eq!(s, StatusCode::OK, "{comment}");
        assert_eq!(comment.get("body"), Some(&json!("ok")));

        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[tokio::test]
    async fn rest_pr_draft_create_toggle_and_block_merge() -> Result<()> {
        let (base, svc) = seeded_service("pr-draft")?;
        let (app, _) = build_router(Arc::clone(&svc));

        let (s, ready_pr) = post_json(
            &app,
            "/api/v1/repos/demo/prs",
            &json!({ "head_branch": "drover/issue-3", "base_branch": "main", "title": "Ready" }),
        )
        .await?;
        assert_eq!(s, StatusCode::OK, "{ready_pr}");
        assert_eq!(ready_pr.get("draft"), Some(&json!(false)));

        let (s, draft_pr) = post_json(
            &app,
            "/api/v1/repos/demo/prs",
            &json!({ "head_branch": "drover/issue-3", "base_branch": "main", "title": "WIP", "draft": true }),
        )
        .await?;
        assert_eq!(s, StatusCode::OK, "{draft_pr}");
        assert_eq!(draft_pr.get("draft"), Some(&json!(true)));
        let n = draft_pr.get("number").and_then(Value::as_u64).unwrap_or_default();
        let uri = format!("/api/v1/repos/demo/prs/{n}");
        let merge_uri = format!("{uri}/merge");

        assert_eq!(get_json(&app, &uri).await?.get("draft"), Some(&json!(true)));
        assert_eq!(
            get_json(&app, "/api/v1/repos/demo/prs").await?.pointer("/0/draft"),
            Some(&json!(true))
        );

        let (s, err) = post_json(&app, &merge_uri, &json!({ "allow_main": true })).await?;
        assert_eq!(s, StatusCode::CONFLICT, "{err}");
        assert_eq!(err.get("error"), Some(&json!("cannot merge a draft pull request")));

        let (s, ready) = send_json(&app, "PATCH", &uri, &json!({ "draft": false })).await?;
        assert_eq!(s, StatusCode::OK, "{ready}");
        assert_eq!(ready.get("draft"), Some(&json!(false)));
        let (s, back_to_draft) = send_json(&app, "PATCH", &uri, &json!({ "draft": true })).await?;
        assert_eq!(s, StatusCode::OK, "{back_to_draft}");
        assert_eq!(back_to_draft.get("draft"), Some(&json!(true)));
        let (s, _) = send_json(&app, "PATCH", &uri, &json!({ "draft": false })).await?;
        assert_eq!(s, StatusCode::OK);

        let (s, merged) = post_json(&app, &merge_uri, &json!({ "allow_main": true })).await?;
        assert_eq!(s, StatusCode::OK, "{merged}");
        assert_eq!(merged.get("state"), Some(&json!("merged")));
        assert_eq!(merged.get("draft"), Some(&json!(false)));

        drop(std::fs::remove_dir_all(&base));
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
        let (base, svc) = seeded_service("mcp-draft")?;

        let (is_err, created) = call_mcp_json(
            &svc,
            "anvil_pr_create",
            &json!({ "repo": "demo", "head_branch": "drover/issue-3", "base_branch": "main", "title": "WIP", "draft": true }),
        )?;
        assert!(!is_err, "{created}");
        assert_eq!(created.get("draft"), Some(&json!(true)));
        let n = created.get("number").and_then(Value::as_u64).unwrap_or_default();

        let (is_err, listed) = call_mcp_json(&svc, "anvil_prs_list", &json!({ "repo": "demo" }))?;
        assert!(!is_err, "{listed}");
        assert_eq!(listed.pointer("/0/draft"), Some(&json!(true)));

        let (is_err, blocked) = call_mcp_json(
            &svc,
            "anvil_pr_merge",
            &json!({ "repo": "demo", "number": n, "allow_main": true }),
        )?;
        assert!(is_err, "{blocked}");
        assert!(blocked.to_string().contains("cannot merge a draft pull request"));

        let (is_err, ready) = call_mcp_json(
            &svc,
            "anvil_pr_update",
            &json!({ "repo": "demo", "number": n, "draft": false }),
        )?;
        assert!(!is_err, "{ready}");
        assert_eq!(ready.get("draft"), Some(&json!(false)));

        let (is_err, merged) = call_mcp_json(
            &svc,
            "anvil_pr_merge",
            &json!({ "repo": "demo", "number": n, "allow_main": true }),
        )?;
        assert!(!is_err, "{merged}");
        assert_eq!(merged.get("state"), Some(&json!("merged")));

        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    #[tokio::test]
    async fn mcp_pr_rejects_malformed_draft_and_typed_args() -> Result<()> {
        let (base, svc) = seeded_service("mcp-draft-invalid")?;

        // Invalid `draft` or `issue` types on create must error before inserting a PR.
        for bad_draft in [json!("true"), json!("false"), json!(1), json!(null)] {
            assert_mcp_err(
                &svc,
                "anvil_pr_create",
                &json!({ "repo": "demo", "head_branch": "drover/issue-3", "base_branch": "main", "title": "WIP", "draft": bad_draft }),
                "`draft` must be a boolean",
            )?;
        }
        assert_mcp_err(
            &svc,
            "anvil_pr_create",
            &json!({ "repo": "demo", "head_branch": "drover/issue-3", "base_branch": "main", "title": "Bad issue", "issue": "1" }),
            "`issue` must be a non-negative integer",
        )?;
        anyhow::ensure!(
            svc.list_prs("demo", false)?.is_empty(),
            "rejected anvil_pr_create calls must not create any PR"
        );

        let pr = svc.create_pr("demo", None, "drover/issue-3", "main", "Original", "", false, "test")?;

        // Invalid `draft` on update must error before mutating title/body/draft.
        for bad_draft in [json!("true"), json!(0), json!(null)] {
            assert_mcp_err(
                &svc,
                "anvil_pr_update",
                &json!({ "repo": "demo", "number": pr.number, "title": "Still WIP", "draft": bad_draft }),
                "`draft` must be a boolean",
            )?;
        }
        let unchanged = svc.get_pr("demo", pr.number)?;
        assert_eq!(unchanged.title, "Original");
        assert!(!unchanged.draft);

        // Other optional booleans must also reject non-boolean values.
        assert_mcp_err(
            &svc,
            "anvil_pr_merge",
            &json!({ "repo": "demo", "number": pr.number, "allow_main": "true" }),
            "`allow_main` must be a boolean",
        )?;
        assert_eq!(svc.get_pr("demo", pr.number)?.state, "open");
        assert_mcp_err(
            &svc,
            "anvil_prs_list",
            &json!({ "repo": "demo", "open": "false" }),
            "`open` must be a boolean",
        )?;

        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }

    fn call_mcp_ok(svc: &AnvilService, name: &str, args: &Value) -> Result<Value> {
        let (is_err, body) = call_mcp_json(svc, name, args)?;
        anyhow::ensure!(!is_err, "unexpected MCP error for {name}: {body}");
        Ok(body)
    }

    fn assert_mcp_pr_empty_body_updates(svc: &AnvilService) -> Result<()> {
        let created = call_mcp_ok(
            svc,
            "anvil_pr_create",
            &json!({
                "repo": "demo", "head_branch": "drover/issue-3", "base_branch": "main",
                "title": "WIP", "body": "old text", "draft": true
            }),
        )?;
        let pr_n = created.get("number").and_then(Value::as_u64).unwrap_or_default();

        // Clearing body alongside marking ready must clear the body, not silently drop it.
        let cleared_ready = call_mcp_ok(
            svc,
            "anvil_pr_update",
            &json!({ "repo": "demo", "number": pr_n, "body": "", "draft": false }),
        )?;
        assert_eq!(cleared_ready.get("body"), Some(&json!("")));
        assert_eq!(cleared_ready.get("draft"), Some(&json!(false)));
        assert_eq!(cleared_ready.get("title"), Some(&json!("WIP")));
        let stored_pr = svc.get_pr("demo", pr_n)?;
        assert_eq!((stored_pr.body.as_str(), stored_pr.draft), ("", false));

        // Clearing body alone must also be accepted as a real edit and clear the stored body.
        call_mcp_ok(
            svc,
            "anvil_pr_update",
            &json!({ "repo": "demo", "number": pr_n, "body": "replacement" }),
        )?;
        assert_eq!(svc.get_pr("demo", pr_n)?.body, "replacement");
        let cleared_only = call_mcp_ok(
            svc,
            "anvil_pr_update",
            &json!({ "repo": "demo", "number": pr_n, "body": "" }),
        )?;
        assert_eq!(cleared_only.get("body"), Some(&json!("")));
        assert_eq!(svc.get_pr("demo", pr_n)?.body, "");

        // Non-string body values are still rejected.
        for bad_body in [json!(null), json!(123)] {
            assert_mcp_err(
                svc,
                "anvil_pr_update",
                &json!({ "repo": "demo", "number": pr_n, "body": bad_body }),
                "`body` must be a string",
            )?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn mcp_updates_preserve_explicit_empty_strings() -> Result<()> {
        let (base, svc) = seeded_service("mcp-empty-body")?;
        assert_mcp_pr_empty_body_updates(&svc)?;

        // Issue updates must likewise preserve an explicit empty body.
        let issue = svc.create_issue("demo", "Issue title", "old issue body", &[], "test")?;
        let updated_issue = call_mcp_ok(
            &svc,
            "anvil_issue_update",
            &json!({ "repo": "demo", "number": issue.number, "body": "" }),
        )?;
        assert_eq!(updated_issue.get("body"), Some(&json!("")));
        assert_eq!(updated_issue.get("title"), Some(&json!("Issue title")));
        assert_eq!(svc.get_issue("demo", issue.number)?.body, "");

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
        let pr = svc.create_pr("demo", None, "feat/1", "staging", "feat", "", false, "test")?;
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

    #[cfg(unix)]
    fn seed_mergeable_pr(tag: &str, timeout: std::time::Duration) -> Result<(PathBuf, Arc<AnvilService>, u64)> {
        let base = unique_dir(tag);
        let (forge, work) = (base.join("forge"), base.join("work"));
        let svc = Arc::new(AnvilService::open_memory(forge.clone())?.with_pr_lock_timeout(timeout));
        svc.create_repo("demo", "staging", "test")?;
        std::fs::create_dir_all(&work)?;
        for args in [
            &["init", "-q", "-b", "staging"][..],
            &["config", "user.name", "t"],
            &["config", "user.email", "t@local"],
        ] {
            git(&work, args)?;
        }
        std::fs::write(work.join("a.txt"), "base\n")?;
        git(&work, &["add", "."])?;
        git(&work, &["commit", "-qm", "init"])?;
        git(
            &work,
            &["remote", "add", "origin", &forge.join("demo.git").to_string_lossy()],
        )?;
        git(&work, &["push", "-q", "origin", "staging"])?;
        git(&work, &["checkout", "-qb", "feat/1"])?;
        std::fs::write(work.join("b.txt"), "feat\n")?;
        git(&work, &["add", "."])?;
        git(&work, &["commit", "-qm", "feat"])?;
        git(&work, &["push", "-q", "origin", "feat/1"])?;
        let pr = svc.create_pr("demo", None, "feat/1", "staging", "Lock test", "", false, "test")?;
        Ok((base, svc, pr.number))
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reviewed_merge_requires_the_current_checked_head() -> Result<()> {
        let (base, svc, n) = seed_mergeable_pr("reviewed-head", std::time::Duration::from_secs(2))?;
        let (app, _) = build_router(Arc::clone(&svc));
        let uri = format!("/api/v1/repos/demo/prs/{n}/merge-reviewed");
        let work = base.join("work");
        let repo_dir = base.join("forge/demo.git");
        let staging = || git(&repo_dir, &["rev-parse", "refs/heads/staging"]);
        let before = staging()?;
        let reviewed = svc.get_pr("demo", n)?.head_sha;
        svc.set_check("demo", &reviewed, "drover/checks", "pass", "", "test")?;
        let moved = push_change(&work, "second change")?;
        svc.set_check("demo", &moved, "drover/checks", "pass", "", "test")?;

        let (status, body) = post_json(&app, &uri, &json!({"expected_head": reviewed})).await?;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(body
            .get("error")
            .and_then(Value::as_str)
            .is_some_and(|s| s.contains("head changed")));
        assert!(body.get("code").is_none());
        assert_eq!(staging()?, before);
        let open = svc.get_pr("demo", n)?;
        assert_eq!(open.head_sha, moved);
        assert_eq!(open.state, "open");
        assert!(open.merge_sha.is_none());
        let events = svc.recent_events(Some("demo"), 50)?;
        assert!(events
            .iter()
            .any(|e| e.kind == "pr.synchronize" && e.data.get("sha").and_then(Value::as_str) == Some(&moved)));
        assert!(!events.iter().any(|e| e.kind == "pr.merged"));

        let (status, merged) = post_json(&app, &uri, &json!({"expected_head": moved, "actor": "drover"})).await?;
        assert_eq!(status, StatusCode::OK, "{merged}");
        assert_eq!(merged.get("head_sha").and_then(Value::as_str), Some(moved.as_str()));
        assert_eq!(merged.get("state").and_then(Value::as_str), Some("merged"));
        assert_eq!(
            merged.get("merge_sha").and_then(Value::as_str),
            Some(staging()?.as_str())
        );
        assert_ne!(staging()?, before);
        let events = svc.recent_events(Some("demo"), 50)?;
        assert_eq!(
            events
                .iter()
                .filter(|e| e.kind == "pr.merged" && e.actor == "drover")
                .count(),
            1
        );
        drop(std::fs::remove_dir_all(base));
        Ok(())
    }

    /// Replace `branch` of a green reviewed-merge PR with a same-named tag, then request the merge. Asserts the
    /// refusal names `branch` and leaves the PR open with no `pr.merged` event. Returns the status and the `staging`
    /// branch before and after (`None` when absent).
    #[cfg(unix)]
    async fn reviewed_merge_after_tagging_away(
        name: &str,
        branch: &str,
    ) -> Result<(StatusCode, Option<String>, Option<String>)> {
        let (base, svc, n) = seed_mergeable_pr(name, std::time::Duration::from_secs(2))?;
        let (app, _) = build_router(Arc::clone(&svc));
        let uri = format!("/api/v1/repos/demo/prs/{n}/merge-reviewed");
        let repo_dir = base.join("forge/demo.git");
        let staging = || git(&repo_dir, &["rev-parse", "--verify", "-q", "refs/heads/staging"]).ok();
        let before = staging();
        let head = svc.get_pr("demo", n)?.head_sha;
        svc.set_check("demo", &head, "drover/checks", "pass", "", "test")?;
        let full = format!("refs/heads/{branch}");
        git(&repo_dir, &["tag", branch, &full])?;
        git(&repo_dir, &["update-ref", "-d", &full])?;

        let (status, body) = post_json(&app, &uri, &json!({"expected_head": head})).await?;
        assert!(
            body.get("error")
                .and_then(Value::as_str)
                .is_some_and(|s| s.contains(branch)),
            "{status} {body}"
        );
        let open = svc.get_pr("demo", n)?;
        assert_eq!(open.state, "open");
        assert!(open.merge_sha.is_none());
        let events = svc.recent_events(Some("demo"), 50)?;
        assert!(!events.iter().any(|e| e.kind == "pr.merged"));
        let after = staging();
        drop(std::fs::remove_dir_all(base));
        Ok((status, before, after))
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
        use std::os::unix::fs::PermissionsExt;
        let (base, svc, n) = seed_mergeable_pr("reviewed-hook-deny", std::time::Duration::from_secs(2))?;
        let (app, _) = build_router(Arc::clone(&svc));
        let uri = format!("/api/v1/repos/demo/prs/{n}/merge-reviewed");
        let head = svc.get_pr("demo", n)?.head_sha;
        svc.set_check("demo", &head, "drover/checks", "pass", "", "test")?;
        let hook = base.join("forge/demo.git/hooks/pre-receive.chained");
        std::fs::write(&hook, "#!/bin/sh\necho 'site policy says no' >&2\nexit 1\n")?;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))?;
        let (status, body) = post_json(&app, &uri, &json!({"expected_head": head})).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        let err = body.get("error").and_then(Value::as_str).unwrap_or_default();
        assert!(
            err.contains("site policy says no") && !err.contains("moved or was deleted"),
            "{err}"
        );
        assert_eq!(svc.get_pr("demo", n)?.state, "open");
        drop(std::fs::remove_dir_all(base));
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reviewed_merge_returns_conflict_when_the_base_moves_at_receive_time() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let (base, svc, n) = seed_mergeable_pr("reviewed-receive-race", std::time::Duration::from_secs(2))?;
        let (app, _) = build_router(Arc::clone(&svc));
        let uri = format!("/api/v1/repos/demo/prs/{n}/merge-reviewed");
        let head = svc.get_pr("demo", n)?.head_sha;
        svc.set_check("demo", &head, "drover/checks", "pass", "", "test")?;
        let repo_dir = base.join("forge/demo.git");
        let hook = repo_dir.join("hooks/pre-receive.chained");
        std::fs::write(
            &hook,
            "#!/bin/sh\nunset GIT_QUARANTINE_PATH GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES\n\
             git update-ref refs/heads/staging refs/heads/feat/1 || exit 1\n",
        )?;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))?;
        let (status, body) = post_json(&app, &uri, &json!({"expected_head": head})).await?;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(git(&repo_dir, &["rev-parse", "refs/heads/staging"])?, head);
        let open = svc.get_pr("demo", n)?;
        assert_eq!(open.state, "open");
        assert!(open.merge_sha.is_none());
        assert!(!svc
            .recent_events(Some("demo"), 50)?
            .iter()
            .any(|e| e.kind == "pr.merged"));
        drop(std::fs::remove_dir_all(base));
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn reviewed_merge_marks_only_git_content_conflicts_for_rebase() -> Result<()> {
        let (base, svc, n) = seed_mergeable_pr("reviewed-conflict", std::time::Duration::from_secs(2))?;
        let (app, _) = build_router(Arc::clone(&svc));
        let uri = format!("/api/v1/repos/demo/prs/{n}/merge-reviewed");
        let work = base.join("work");
        let head = push_change(&work, "feature")?;
        git(&work, &["checkout", "-qb", "feat/2", "staging"])?;
        push_change(&work, "different base")?;
        let other = svc.create_pr("demo", None, "feat/2", "staging", "other", "", false, "test")?;
        svc.merge_pr("demo", other.number, false, "test")?;
        let before = git(&base.join("forge/demo.git"), &["rev-parse", "staging"])?;
        svc.set_check("demo", &head, "drover/checks", "pass", "", "test")?;
        let (status, body) = post_json(&app, &uri, &json!({"expected_head": head})).await?;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body.get("code").and_then(Value::as_str), Some("merge_conflict"));
        assert_eq!(git(&base.join("forge/demo.git"), &["rev-parse", "staging"])?, before);
        assert_eq!(svc.get_pr("demo", n)?.state, "open");
        drop(std::fs::remove_dir_all(base));
        Ok(())
    }

    #[cfg(unix)]
    async fn reject_bad_merge_inputs(app: &axum::Router, uri: &str, head: &str) -> Result<()> {
        for payload in [
            json!({}),
            json!({"expected_head": null}),
            json!({"expected_head": head, "allow_main": true}),
        ] {
            let res = app
                .clone()
                .oneshot(
                    Request::post(uri)
                        .header("content-type", "application/json")
                        .body(Body::from(payload.to_string()))?,
                )
                .await?;
            assert_eq!(res.status(), StatusCode::UNPROCESSABLE_ENTITY);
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
        let (base, svc, n) = seed_mergeable_pr("reviewed-preconditions", std::time::Duration::from_secs(2))?;
        let (app, _) = build_router(Arc::clone(&svc));
        let uri = format!("/api/v1/repos/demo/prs/{n}/merge-reviewed");
        let head = svc.get_pr("demo", n)?.head_sha;
        let repo_dir = base.join("forge/demo.git");
        let before = git(&repo_dir, &["rev-parse", "staging"])?;
        reject_bad_merge_inputs(&app, &uri, &head).await?;
        let request = json!({"expected_head": head});
        for state in [None, Some("fail")] {
            if let Some(state) = state {
                svc.set_check("demo", &head, "drover/checks", state, "", "test")?;
            }
            let (status, body) = post_json(&app, &uri, &request).await?;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert!(body
                .get("error")
                .and_then(Value::as_str)
                .is_some_and(|s| s.contains("drover/checks")));
        }
        svc.set_check("demo", &head, "drover/checks", "pass", "", "test")?;
        svc.update_pr("demo", n, None, None, Some(true), "test")?;
        assert_eq!(post_json(&app, &uri, &request).await?.0, StatusCode::CONFLICT);
        svc.update_pr("demo", n, None, None, Some(false), "test")?;
        svc.set_protection("demo", None, Some(&["extra".into()]), None, "test")?;
        let (status, body) = post_json(&app, &uri, &request).await?;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body
            .get("error")
            .and_then(Value::as_str)
            .is_some_and(|s| s.contains("extra=missing")));
        svc.set_check("demo", &head, "extra", "pass", "", "test")?;
        for target in ["main", "master"] {
            let pr = svc.create_pr("demo", None, "feat/1", target, "blocked", "", false, "test")?;
            let prod = format!("/api/v1/repos/demo/prs/{}/merge-reviewed", pr.number);
            let (status, body) = post_json(&app, &prod, &request).await?;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert!(body
                .get("error")
                .and_then(Value::as_str)
                .is_some_and(|s| s.contains("allow_main")));
        }
        assert_eq!(svc.get_pr("demo", n)?.state, "open");
        assert_eq!(git(&repo_dir, &["rev-parse", "staging"])?, before);
        assert!(!svc
            .recent_events(Some("demo"), 50)?
            .iter()
            .any(|e| e.kind == "pr.merged"));
        drop(std::fs::remove_dir_all(base));
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn http_pr_update_returns_conflict_on_pr_lock_timeout() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        use std::time::Duration;

        let (base, svc, pr_number) = seed_mergeable_pr("pr-lock-conflict", Duration::from_millis(80))?;
        let (paused, resume) = (base.join("paused.fifo"), base.join("resume.fifo"));
        let mk = std::process::Command::new("mkfifo").args([&paused, &resume]).output()?;
        anyhow::ensure!(mk.status.success(), "mkfifo failed");
        let hook = base.join("forge/demo.git/hooks/pre-receive.chained");
        std::fs::write(
            &hook,
            format!(
                "#!/bin/sh\nprintf '1\\n' > '{}'\ncat '{}' > /dev/null\n",
                paused.display(),
                resume.display()
            ),
        )?;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))?;

        let (tx, rx) = std::sync::mpsc::channel();
        let paused_reader = std::thread::spawn(move || drop(tx.send(std::fs::read(&paused))));
        let merge_svc = Arc::clone(&svc);
        let merge_task = tokio::task::spawn_blocking(move || merge_svc.merge_pr("demo", pr_number, false, "merger"));
        rx.recv_timeout(Duration::from_secs(30))
            .map_err(|_| anyhow::anyhow!("timed out waiting for pre-receive hook"))??;
        paused_reader.join().map_err(|_| anyhow::anyhow!("reader panicked"))?;

        let (app, _) = build_router(Arc::clone(&svc));
        let resp = app
            .oneshot(
                Request::builder()
                    .method("PATCH")
                    .uri(format!("/api/v1/repos/demo/prs/{pr_number}"))
                    .header("content-type", "application/json")
                    .body(Body::from(json!({ "draft": true }).to_string()))?,
            )
            .await?;
        let status = resp.status();
        let body = axum::body::to_bytes(resp.into_body(), 1024 * 64).await?;
        std::fs::write(&resume, b"go")?;
        let merged = merge_task.await??;

        assert_eq!(status, StatusCode::CONFLICT, "body: {}", String::from_utf8_lossy(&body));
        assert_eq!(merged.state, "merged");
        drop(std::fs::remove_dir_all(&base));
        Ok(())
    }
}
