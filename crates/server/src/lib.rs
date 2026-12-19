#![allow(clippy::print_stderr, reason = "daemon prints listening address to stderr")]

pub mod api;
pub mod git_http;
pub mod mcp;

use anvil_core::AnvilService;
use anyhow::Result;
use api::AppState;
use axum::Router;
use std::net::SocketAddr;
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
        .merge(git_http::router())
        .merge(mcp::router())
        .with_state(state);
    (router, events_tx)
}

pub async fn serve(service: Arc<AnvilService>, bind: &str) -> Result<()> {
    let (router, _) = build_router(service);
    let addr: SocketAddr = bind.parse()?;
    let listener = tokio::net::TcpListener::bind(addr).await?;
    eprintln!("anvil listening on http://{addr}");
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
        assert_eq!(tools.len(), 14);
        Ok(())
    }

    async fn post_json(app: &axum::Router, uri: &str, payload: &Value) -> Result<(StatusCode, Value)> {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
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

        let patch = json!({ "require_checks": ["gatekeeper"] });
        let resp = app.clone().oneshot(request("PATCH", Some(patch))?).await?;
        assert_eq!(resp.status(), StatusCode::OK);
        let stored = svc.get_protection("demo")?;
        assert_eq!(stored.require_checks, ["gatekeeper"]);
        assert_eq!(stored.protected_branches, ["main", "master", "staging"]);

        let bad = json!({ "protected_branches": ["$(touch pwned)"] });
        let resp = app.oneshot(request("PATCH", Some(bad))?).await?;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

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
