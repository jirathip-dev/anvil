use crate::api::AppState;
use axum::body::{to_bytes, Body};
use axum::extract::{Path, State};
use axum::http::{HeaderName, HeaderValue, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use axum::Router;
use std::process::Stdio;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

pub(crate) fn router() -> Router<AppState> {
    Router::new().route("/git/{*rest}", any(git_smart_http))
}

async fn git_smart_http(State(st): State<AppState>, Path(rest): Path<String>, req: Request<Body>) -> Response {
    if rest.contains("..") {
        return (StatusCode::BAD_REQUEST, "invalid path").into_response();
    }
    let method = req.method().as_str().to_string();
    let query = req.uri().query().unwrap_or("").to_string();
    let content_type = req
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();

    let body_bytes = match to_bytes(req.into_body(), 128 * 1024 * 1024).await {
        Ok(b) => b,
        Err(e) => return (StatusCode::PAYLOAD_TOO_LARGE, e.to_string()).into_response(),
    };

    let mut cmd = Command::new("git");
    cmd.arg("http-backend")
        .env("GIT_PROJECT_ROOT", &st.service.forge_dir)
        .env("GIT_HTTP_EXPORT_ALL", "1")
        .env("REMOTE_USER", "anvil")
        // Protection bypasses must never leak from the daemon's own env into a client push.
        .env_remove(anvil_core::protect::INTERNAL_MERGE_ENV)
        .env_remove(anvil_core::protect::OWNER_TOKEN_ENV)
        .env("REQUEST_METHOD", &method)
        .env("PATH_INFO", format!("/{rest}"))
        .env("QUERY_STRING", &query)
        .env("CONTENT_TYPE", &content_type)
        .env("CONTENT_LENGTH", body_bytes.len().to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };

    if let Some(mut stdin) = child.stdin.take() {
        drop(stdin.write_all(&body_bytes).await);
    }

    let output = match child.wait_with_output().await {
        Ok(o) => o,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };

    let raw = output.stdout;
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|p| (p, 4usize))
        .or_else(|| raw.windows(2).position(|w| w == b"\n\n").map(|p| (p, 2usize)));

    let Some((hdr_end, sep_len)) = split else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            String::from_utf8_lossy(&output.stderr).to_string(),
        )
            .into_response();
    };

    let hdr_text = String::from_utf8_lossy(raw.get(..hdr_end).unwrap_or_default());
    let resp_body = raw.get(hdr_end + sep_len..).unwrap_or_default().to_vec();

    let mut status = StatusCode::OK;
    let mut builder = Response::builder();
    for line in hdr_text.lines() {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        if key.eq_ignore_ascii_case("Status") {
            if let Some(code_str) = val.split_whitespace().next() {
                if let Ok(code) = code_str.parse::<u16>() {
                    if let Ok(sc) = StatusCode::from_u16(code) {
                        status = sc;
                    }
                }
            }
            continue;
        }
        if let (Ok(hn), Ok(hv)) = (HeaderName::from_bytes(key.as_bytes()), HeaderValue::from_str(val)) {
            builder = builder.header(hn, hv);
        }
    }

    if method == "POST" && rest.ends_with("git-receive-pack") && status.is_success() {
        if let Some(repo) = pushed_repo(&rest) {
            let service = std::sync::Arc::clone(&st.service);
            // Best-effort: reads also resolve the live tip, so a failed sweep self-heals on next read.
            drop(tokio::task::spawn_blocking(move || service.sync_pr_heads(&repo, "git-push")).await);
        }
        st.notify();
    }

    builder
        .status(status)
        .body(Body::from(resp_body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// Repo name from a Smart HTTP path such as `drover.git/git-receive-pack`.
fn pushed_repo(rest: &str) -> Option<String> {
    let (repo_dir, _) = rest.trim_start_matches('/').split_once('/')?;
    repo_dir.strip_suffix(".git").map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::pushed_repo;

    #[test]
    fn pushed_repo_parses_receive_pack_path() {
        assert_eq!(pushed_repo("drover.git/git-receive-pack").as_deref(), Some("drover"));
        assert_eq!(pushed_repo("/anvil.git/git-receive-pack").as_deref(), Some("anvil"));
        assert_eq!(pushed_repo("git-receive-pack"), None);
        assert_eq!(pushed_repo("drover/git-receive-pack"), None);
    }
}
