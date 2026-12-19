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
        let run = |args: &[&str]| -> Result<()> {
            let st = std::process::Command::new("git")
                .current_dir(&work)
                .args(args)
                .status()?;
            anyhow::ensure!(st.success(), "git {args:?} failed");
            Ok(())
        };
        std::fs::create_dir_all(&work)?;
        run(&["init", "-b", "staging"])?;
        run(&["config", "user.name", "t"])?;
        run(&["config", "user.email", "t@local"])?;
        std::fs::write(work.join("a.txt"), "hello\n")?;
        run(&["add", "."])?;
        run(&["commit", "-m", "init"])?;
        run(&["remote", "add", "origin", &forge_dir.join("demo.git").to_string_lossy()])?;
        run(&["push", "-u", "origin", "staging"])?;
        run(&["checkout", "-b", "feat/1"])?;
        std::fs::write(work.join("b.txt"), "world\n")?;
        run(&["add", "."])?;
        run(&["commit", "-m", "feat"])?;
        run(&["push", "-u", "origin", "feat/1"])?;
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

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn smart_http_push_updates_pr_head_and_emits_synchronize() -> Result<()> {
        let base = std::env::temp_dir().join(format!("anvil-srv-push-{}", std::process::id()));
        drop(std::fs::remove_dir_all(&base));
        let work = base.join("work");
        let svc = Arc::new(AnvilService::open_memory(base.join("forge"))?);
        svc.create_repo("demo", "staging", "test")?;
        let (app, _) = build_router(Arc::clone(&svc));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let remote = format!("http://{}/git/demo.git", listener.local_addr()?);
        let server = tokio::spawn(async move { axum::serve(listener, app).await });

        std::fs::create_dir_all(&work)?;
        git(&work, &["init", "-q", "-b", "staging"])?;
        git(&work, &["config", "user.name", "t"])?;
        git(&work, &["config", "user.email", "t@local"])?;
        git(&work, &["remote", "add", "origin", &remote])?;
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
