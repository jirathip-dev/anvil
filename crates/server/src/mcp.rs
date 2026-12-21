use crate::api::AppState;
use anvil_core::AnvilService;
use anyhow::Result;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::{self, BufRead, Write};
use std::sync::Arc;

const PROTOCOL_VERSION: &str = "2025-03-26";

#[derive(Debug, Deserialize)]
pub struct RpcRequest {
    #[allow(dead_code, reason = "deserialized JSON-RPC version field")]
    pub jsonrpc: Option<String>,
    pub id: Option<Value>,
    pub method: String,
    #[serde(default)]
    pub params: Value,
}

#[derive(Debug, Serialize)]
pub struct RpcResponse {
    pub jsonrpc: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

#[derive(Debug, Serialize)]
pub struct RpcError {
    pub code: i32,
    pub message: String,
}

impl RpcResponse {
    fn ok(id: Option<Value>, result: Value) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: Some(result),
            error: None,
        }
    }

    fn err(id: Option<Value>, code: i32, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: None,
            error: Some(RpcError {
                code,
                message: message.into(),
            }),
        }
    }
}

pub fn router() -> Router<AppState> {
    Router::new().route("/mcp", post(mcp_http))
}

fn extract_bearer(headers: &HeaderMap) -> Option<&str> {
    let raw = headers.get(axum::http::header::AUTHORIZATION)?.to_str().ok()?;
    raw.strip_prefix("Bearer ").map(str::trim)
}

async fn mcp_http(State(st): State<AppState>, headers: HeaderMap, Json(req): Json<RpcRequest>) -> Response {
    let Some(token) = extract_bearer(&headers) else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "missing Bearer agent key" })),
        )
            .into_response();
    };
    let key_name = match st.service.verify_agent_key(token) {
        Ok(Some(name)) => name,
        Ok(None) => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({ "error": "invalid or revoked agent key" })),
            )
                .into_response();
        }
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": err.to_string() })),
            )
                .into_response();
        }
    };

    let svc = Arc::clone(&st.service);
    let actor = format!("mcp:{key_name}");
    let is_mutation = req.method == "tools/call";
    let res = tokio::task::spawn_blocking(move || handle_request(&svc, &actor, &req)).await;
    if is_mutation {
        st.notify();
    }
    match res {
        Ok(Some(resp)) => (StatusCode::OK, Json(resp)).into_response(),
        Ok(None) => StatusCode::ACCEPTED.into_response(),
        Err(err) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(RpcResponse::err(None, -32603, err.to_string())),
        )
            .into_response(),
    }
}

pub fn serve_stdio(svc: &AnvilService) -> Result<()> {
    let stdin = io::stdin();
    let mut stdout = io::stdout().lock();
    for line in stdin.lock().lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<RpcRequest>(trimmed) {
            Ok(req) => handle_request(svc, "mcp:stdio", &req),
            Err(e) => Some(RpcResponse::err(None, -32700, format!("parse error: {e}"))),
        };
        if let Some(r) = resp {
            serde_json::to_writer(&mut stdout, &r)?;
            stdout.write_all(b"\n")?;
            stdout.flush()?;
        }
    }
    Ok(())
}

pub fn handle_request(svc: &AnvilService, actor: &str, req: &RpcRequest) -> Option<RpcResponse> {
    if req.method.starts_with("notifications/") {
        return None;
    }
    let id = req.id.clone();
    let resp = match req.method.as_str() {
        "initialize" => RpcResponse::ok(
            id,
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": { "name": "anvil", "version": env!("CARGO_PKG_VERSION") }
            }),
        ),
        "ping" => RpcResponse::ok(id, json!({})),
        "tools/list" => RpcResponse::ok(id, json!({ "tools": tool_definitions() })),
        "tools/call" => {
            let name = req.params.get("name").and_then(Value::as_str).unwrap_or_default();
            let args = req.params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            match call_tool(svc, actor, name, &args) {
                Ok(val) => {
                    let text = serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string());
                    RpcResponse::ok(
                        id,
                        json!({
                            "content": [{ "type": "text", "text": text }],
                            "isError": false
                        }),
                    )
                }
                Err(err) => RpcResponse::ok(
                    id,
                    json!({
                        "content": [{ "type": "text", "text": format!("error: {err}") }],
                        "isError": true
                    }),
                ),
            }
        }
        other => RpcResponse::err(id, -32601, format!("method not found: {other}")),
    };
    Some(resp)
}

fn req_str<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("missing required string parameter `{key}`"))
}

fn req_u64(args: &Value, key: &str) -> Result<u64> {
    args.get(key)
        .and_then(Value::as_u64)
        .ok_or_else(|| anyhow::anyhow!("missing required integer parameter `{key}`"))
}

fn opt_str<'a>(args: &'a Value, key: &str) -> Result<Option<&'a str>> {
    match args.get(key) {
        None => Ok(None),
        Some(v) => v
            .as_str()
            .map(Some)
            .ok_or_else(|| anyhow::anyhow!("parameter `{key}` must be a string")),
    }
}

fn opt_nonempty_str<'a>(args: &'a Value, key: &str) -> Result<Option<&'a str>> {
    Ok(opt_str(args, key)?.filter(|s| !s.is_empty()))
}

fn opt_bool(args: &Value, key: &str) -> Result<Option<bool>> {
    match args.get(key) {
        None => Ok(None),
        Some(v) => v
            .as_bool()
            .map(Some)
            .ok_or_else(|| anyhow::anyhow!("parameter `{key}` must be a boolean")),
    }
}

fn opt_u64(args: &Value, key: &str) -> Result<Option<u64>> {
    match args.get(key) {
        None => Ok(None),
        Some(v) => v
            .as_u64()
            .map(Some)
            .ok_or_else(|| anyhow::anyhow!("parameter `{key}` must be a non-negative integer")),
    }
}

fn opt_str_vec(args: &Value, key: &str) -> Result<Option<Vec<String>>> {
    match args.get(key) {
        None => Ok(None),
        Some(v) => {
            let arr = v
                .as_array()
                .ok_or_else(|| anyhow::anyhow!("parameter `{key}` must be an array of strings"))?;
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let s = item
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("parameter `{key}` must be an array of strings"))?;
                out.push(s.to_string());
            }
            Ok(Some(out))
        }
    }
}

fn call_tool(svc: &AnvilService, actor: &str, name: &str, args: &Value) -> Result<Value> {
    match name {
        "anvil_repos_list" => Ok(serde_json::to_value(svc.list_repos()?)?),
        "anvil_repo_create" => {
            let repo = req_str(args, "name")?;
            let branch = opt_nonempty_str(args, "default_branch")?.unwrap_or("main");
            Ok(serde_json::to_value(svc.create_repo(repo, branch, actor)?)?)
        }
        "anvil_issues_list" => {
            let repo = req_str(args, "repo")?;
            let open = opt_bool(args, "open")?.unwrap_or(true);
            Ok(serde_json::to_value(svc.list_issues(repo, open)?)?)
        }
        "anvil_issue_get" => {
            let repo = req_str(args, "repo")?;
            let number = req_u64(args, "number")?;
            let issue = svc.get_issue(repo, number)?;
            let comments = svc.list_comments(repo, number)?;
            Ok(json!({ "issue": issue, "comments": comments }))
        }
        "anvil_issue_create" => {
            let repo = req_str(args, "repo")?;
            let title = req_str(args, "title")?;
            let body = opt_str(args, "body")?.unwrap_or("");
            let labels = opt_str_vec(args, "labels")?.unwrap_or_default();
            Ok(serde_json::to_value(
                svc.create_issue(repo, title, body, &labels, actor)?,
            )?)
        }
        "anvil_issue_update" => {
            let repo = req_str(args, "repo")?;
            let number = req_u64(args, "number")?;
            let title = opt_str(args, "title")?;
            let body = opt_str(args, "body")?;
            let state = opt_nonempty_str(args, "state")?;
            let labels = opt_str_vec(args, "labels")?;
            Ok(serde_json::to_value(svc.update_issue(
                repo,
                number,
                title,
                body,
                state,
                labels.as_deref(),
                actor,
            )?)?)
        }
        "anvil_issue_comment" => {
            let repo = req_str(args, "repo")?;
            let number = req_u64(args, "number")?;
            let body = req_str(args, "body")?;
            Ok(serde_json::to_value(svc.add_comment(repo, number, actor, body)?)?)
        }
        "anvil_prs_list" => {
            let repo = req_str(args, "repo")?;
            let open = opt_bool(args, "open")?.unwrap_or(true);
            Ok(serde_json::to_value(svc.list_prs(repo, open)?)?)
        }
        "anvil_pr_create" => {
            let repo = req_str(args, "repo")?;
            let issue = opt_u64(args, "issue")?;
            let head = req_str(args, "head_branch")?;
            let base = opt_nonempty_str(args, "base_branch")?.unwrap_or("staging");
            let title = req_str(args, "title")?;
            let body = opt_str(args, "body")?.unwrap_or("");
            let draft = opt_bool(args, "draft")?.unwrap_or(false);
            Ok(serde_json::to_value(
                svc.create_pr(repo, issue, head, base, title, body, draft, actor)?,
            )?)
        }
        "anvil_pr_update" => {
            let repo = req_str(args, "repo")?;
            let number = req_u64(args, "number")?;
            let title = opt_str(args, "title")?;
            let body = opt_str(args, "body")?;
            let draft = opt_bool(args, "draft")?;
            Ok(serde_json::to_value(
                svc.update_pr(repo, number, title, body, draft, actor)?,
            )?)
        }
        "anvil_pr_diff" => {
            let repo = req_str(args, "repo")?;
            let number = req_u64(args, "number")?;
            Ok(json!({ "diff": svc.pr_diff(repo, number)? }))
        }
        "anvil_pr_merge" => {
            let repo = req_str(args, "repo")?;
            let number = req_u64(args, "number")?;
            let allow_main = opt_bool(args, "allow_main")?.unwrap_or(false);
            Ok(serde_json::to_value(svc.merge_pr(repo, number, allow_main, actor)?)?)
        }
        "anvil_checks_list" => {
            let repo = req_str(args, "repo")?;
            let sha = req_str(args, "sha")?;
            Ok(serde_json::to_value(svc.list_checks(repo, sha)?)?)
        }
        "anvil_check_set" => {
            let repo = req_str(args, "repo")?;
            let sha = req_str(args, "sha")?;
            let cname = req_str(args, "name")?;
            let state = req_str(args, "state")?;
            let summary = opt_str(args, "summary")?.unwrap_or("");
            Ok(serde_json::to_value(
                svc.set_check(repo, sha, cname, state, summary, actor)?,
            )?)
        }
        "anvil_mirror_push" => {
            let repo = req_str(args, "repo")?;
            let remote = req_str(args, "remote_url")?;
            let branch = opt_nonempty_str(args, "branch")?.unwrap_or("main");
            let leak_check = opt_bool(args, "leak_check")?.unwrap_or(true);
            let sha = svc.mirror_push(repo, remote, branch, leak_check, actor)?;
            Ok(json!({ "sha": sha }))
        }
        other => anyhow::bail!("unknown tool `{other}`"),
    }
}

fn tool_def(name: &str, description: &str, schema: &Value) -> Value {
    json!({ "name": name, "description": description, "inputSchema": schema })
}

#[must_use]
pub fn tool_definitions() -> Vec<Value> {
    vec![
        tool_def(
            "anvil_repos_list",
            "List all bare git repositories hosted by Anvil with open issue/PR counts.",
            &json!({"type":"object","properties":{}}),
        ),
        tool_def(
            "anvil_repo_create",
            "Initialize a new bare git repository in Anvil.",
            &json!({"type":"object","required":["name"],"properties":{"name":{"type":"string"},"default_branch":{"type":"string"}}}),
        ),
        tool_def(
            "anvil_issues_list",
            "List issues for a repository.",
            &json!({"type":"object","required":["repo"],"properties":{"repo":{"type":"string"},"open":{"type":"boolean"}}}),
        ),
        tool_def(
            "anvil_issue_get",
            "Get an issue and all its comments.",
            &json!({"type":"object","required":["repo","number"],"properties":{"repo":{"type":"string"},"number":{"type":"integer"}}}),
        ),
        tool_def(
            "anvil_issue_create",
            "Create a new issue.",
            &json!({"type":"object","required":["repo","title"],"properties":{"repo":{"type":"string"},"title":{"type":"string"},"body":{"type":"string"},"labels":{"type":"array","items":{"type":"string"}}}}),
        ),
        tool_def(
            "anvil_issue_update",
            "Update issue title, body, state (open/closed), or labels.",
            &json!({"type":"object","required":["repo","number"],"properties":{"repo":{"type":"string"},"number":{"type":"integer"},"title":{"type":"string"},"body":{"type":"string"},"state":{"type":"string"},"labels":{"type":"array","items":{"type":"string"}}}}),
        ),
        tool_def(
            "anvil_issue_comment",
            "Post a comment on an issue or PR.",
            &json!({"type":"object","required":["repo","number","body"],"properties":{"repo":{"type":"string"},"number":{"type":"integer"},"body":{"type":"string"}}}),
        ),
        tool_def(
            "anvil_prs_list",
            "List pull requests for a repository.",
            &json!({"type":"object","required":["repo"],"properties":{"repo":{"type":"string"},"open":{"type":"boolean"}}}),
        ),
        tool_def(
            "anvil_pr_create",
            "Open a pull request from a pushed branch.",
            &json!({"type":"object","required":["repo","head_branch","title"],"properties":{"repo":{"type":"string"},"issue":{"type":"integer"},"head_branch":{"type":"string"},"base_branch":{"type":"string"},"title":{"type":"string"},"body":{"type":"string"},"draft":{"type":"boolean"}}}),
        ),
        tool_def(
            "anvil_pr_update",
            "Edit a pull request's title, body, and/or draft status (at least one is required).",
            &json!({"type":"object","required":["repo","number"],"properties":{"repo":{"type":"string"},"number":{"type":"integer"},"title":{"type":"string"},"body":{"type":"string"},"draft":{"type":"boolean"}}}),
        ),
        tool_def(
            "anvil_pr_diff",
            "Get unified git diff for a pull request.",
            &json!({"type":"object","required":["repo","number"],"properties":{"repo":{"type":"string"},"number":{"type":"integer"}}}),
        ),
        tool_def(
            "anvil_pr_merge",
            "Merge an open, non-draft pull request into its base branch (refuses draft PRs, and main/master unless allow_main=true).",
            &json!({"type":"object","required":["repo","number"],"properties":{"repo":{"type":"string"},"number":{"type":"integer"},"allow_main":{"type":"boolean"}}}),
        ),
        tool_def(
            "anvil_checks_list",
            "List commit check runs for a SHA.",
            &json!({"type":"object","required":["repo","sha"],"properties":{"repo":{"type":"string"},"sha":{"type":"string"}}}),
        ),
        tool_def(
            "anvil_check_set",
            "Record a commit check status (pending/pass/fail).",
            &json!({"type":"object","required":["repo","sha","name","state"],"properties":{"repo":{"type":"string"},"sha":{"type":"string"},"name":{"type":"string"},"state":{"type":"string"},"summary":{"type":"string"}}}),
        ),
        tool_def(
            "anvil_mirror_push",
            "Mirror a branch to an external git remote with pre-push secret leak scan.",
            &json!({"type":"object","required":["repo","remote_url"],"properties":{"repo":{"type":"string"},"remote_url":{"type":"string"},"branch":{"type":"string"},"leak_check":{"type":"boolean"}}}),
        ),
    ]
}
