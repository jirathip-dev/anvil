use crate::api::AppState;
use axum::body::{to_bytes, Body, Bytes};
use axum::extract::{Path, State};
use axum::http::header::{CONTENT_ENCODING, CONTENT_TYPE};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use axum::Router;
use std::process::{Output, Stdio};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

pub(crate) fn router() -> Router<AppState> {
    Router::new().route("/git/{*rest}", any(git_smart_http))
}

async fn git_smart_http(State(st): State<AppState>, Path(rest): Path<String>, req: Request<Body>) -> Response {
    if rest.contains("..") {
        return (StatusCode::BAD_REQUEST, "invalid path").into_response();
    }
    let Some((repo, tail)) = split_repo(&rest).filter(|(repo, _)| st.service.repo_exists(repo)) else {
        return (StatusCode::NOT_FOUND, "repository not found").into_response();
    };
    let method = req.method().as_str().to_string();
    let query = req.uri().query().unwrap_or("").to_string();
    let headers = req.headers().clone();

    let body_bytes = match to_bytes(req.into_body(), 128 * 1024 * 1024).await {
        Ok(b) => b,
        Err(e) => return (StatusCode::PAYLOAD_TOO_LARGE, e.to_string()).into_response(),
    };

    let mut cmd = Command::from(anvil_core::git::git_command());
    cmd.arg("http-backend")
        .env("GIT_PROJECT_ROOT", &st.service.forge_dir)
        .env("GIT_HTTP_EXPORT_ALL", "1")
        .env("REMOTE_USER", "anvil")
        .env_remove(anvil_core::protect::INTERNAL_MERGE_ENV)
        .env_remove(anvil_core::protect::OWNER_TOKEN_ENV)
        .env("REQUEST_METHOD", &method)
        .env("PATH_INFO", format!("/{repo}.git/{tail}"))
        .env("QUERY_STRING", &query)
        .env("CONTENT_TYPE", header_str(&headers, &CONTENT_TYPE).unwrap_or(""))
        .env("CONTENT_LENGTH", body_bytes.len().to_string());
    for (var, name) in [
        ("HTTP_CONTENT_ENCODING", CONTENT_ENCODING),
        ("HTTP_GIT_PROTOCOL", HeaderName::from_static("git-protocol")),
    ] {
        match header_str(&headers, &name) {
            Some(value) => cmd.env(var, value),
            None => cmd.env_remove(var),
        };
    }

    let output = match output_with_input(cmd, body_bytes).await {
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
        let service = std::sync::Arc::clone(&st.service);
        let repo = repo.to_string();
        drop(tokio::task::spawn_blocking(move || service.sync_pr_heads(&repo, "git-push")).await);
        st.notify();
    }

    builder
        .status(status)
        .body(Body::from(resp_body))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

fn header_str<'a>(headers: &'a HeaderMap, name: &HeaderName) -> Option<&'a str> {
    headers.get(name)?.to_str().ok()
}

pub(crate) async fn output_with_input(mut cmd: Command, input: Bytes) -> std::io::Result<Output> {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdin = child.stdin.take();
    let feed = async move {
        if let Some(mut stdin) = stdin {
            drop(stdin.write_all(&input).await);
        }
    };
    let ((), output) = tokio::join!(feed, child.wait_with_output());
    output
}

fn split_repo(rest: &str) -> Option<(&str, &str)> {
    let (repo_dir, tail) = rest.trim_start_matches('/').split_once('/')?;
    Some((repo_dir.strip_suffix(".git").unwrap_or(repo_dir), tail))
}

#[cfg(test)]
mod tests {
    use super::{output_with_input, split_repo};
    use axum::body::Bytes;
    use std::time::Duration;
    use tokio::process::Command;

    #[tokio::test]
    async fn bug_64_output_is_drained_while_a_large_input_is_written() -> anyhow::Result<()> {
        let input = Bytes::from(vec![b'x'; 4 * 1024 * 1024]);
        let run = output_with_input(Command::new("cat"), input.clone());
        let output = tokio::time::timeout(Duration::from_secs(30), run).await??;
        assert!(output.status.success());
        assert!(output.stdout == input, "cat returned {} bytes", output.stdout.len());
        Ok(())
    }

    #[test]
    fn split_repo_names_the_repo_with_or_without_the_git_suffix() {
        let tail = "git-receive-pack";
        assert_eq!(split_repo("drover.git/git-receive-pack"), Some(("drover", tail)));
        assert_eq!(split_repo("/anvil.git/git-receive-pack"), Some(("anvil", tail)));
        assert_eq!(split_repo("drover/git-receive-pack"), Some(("drover", tail)));
        assert_eq!(
            split_repo("./drover.git/info/refs"),
            Some((".", "drover.git/info/refs"))
        );
        assert_eq!(split_repo("git-receive-pack"), None);
    }
}
