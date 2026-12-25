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
pub(crate) struct RpcRequest {
    #[allow(dead_code, reason = "deserialized JSON-RPC version field")]
    pub(crate) jsonrpc: Option<String>,
    pub(crate) id: Option<Value>,
    pub(crate) method: String,
    #[serde(default)]
    pub(crate) params: Value,
}

#[derive(Debug, Serialize)]
pub(crate) struct RpcResponse {
    pub(crate) jsonrpc: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) id: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) error: Option<RpcError>,
}

#[derive(Debug, Serialize)]
pub(crate) struct RpcError {
    pub(crate) code: i32,
    pub(crate) message: String,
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

    fn is_tool_success(&self) -> bool {
        self.result.as_ref().and_then(|r| r.get("isError")) == Some(&Value::Bool(false))
    }
}

pub(crate) fn router() -> Router<AppState> {
    Router::new().route("/mcp", post(mcp_http))
}

fn json_err(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({ "error": msg.into() }))).into_response()
}

fn extract_bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(axum::http::header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
        .map(str::trim)
}

async fn mcp_http(State(st): State<AppState>, headers: HeaderMap, Json(req): Json<RpcRequest>) -> Response {
    let Some(token) = extract_bearer(&headers) else {
        return json_err(StatusCode::UNAUTHORIZED, "missing Bearer agent key");
    };
    let key_name = match st.service.verify_agent_key(token) {
        Ok(Some(name)) => name,
        Ok(None) => return json_err(StatusCode::UNAUTHORIZED, "invalid or revoked agent key"),
        Err(err) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()),
    };

    let svc = Arc::clone(&st.service);
    let actor = format!("mcp:{key_name}");
    let may_write = is_write_call(&req);
    let res = tokio::task::spawn_blocking(move || handle_request(&svc, &actor, &req)).await;
    match res {
        Ok(Some(resp)) => {
            if may_write && resp.is_tool_success() {
                st.notify();
            }
            (StatusCode::OK, Json(resp)).into_response()
        }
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

pub(crate) fn handle_request(svc: &AnvilService, actor: &str, req: &RpcRequest) -> Option<RpcResponse> {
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
            let (text, is_error) = match call_tool(svc, actor, name, &args) {
                Ok(val) => (
                    serde_json::to_string_pretty(&val).unwrap_or_else(|_| val.to_string()),
                    false,
                ),
                Err(err) => (format!("error: {err}"), true),
            };
            RpcResponse::ok(
                id,
                json!({ "content": [{ "type": "text", "text": text }], "isError": is_error }),
            )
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
    let Some(v) = args.get(key) else {
        return Ok(None);
    };
    let arr = v
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("parameter `{key}` must be an array of strings"))?;
    arr.iter()
        .map(|item| {
            item.as_str()
                .map(ToString::to_string)
                .ok_or_else(|| anyhow::anyhow!("parameter `{key}` must be an array of strings"))
        })
        .collect::<Result<Vec<_>>>()
        .map(Some)
}

fn to_val<T: Serialize>(res: Result<T>) -> Result<Value> {
    Ok(serde_json::to_value(res?)?)
}

fn call_tool(svc: &AnvilService, actor: &str, name: &str, args: &Value) -> Result<Value> {
    let s = |k| req_str(args, k);
    let u = |k| req_u64(args, k);
    let o = |k| opt_str(args, k);
    match name {
        "anvil_repos_list" => to_val(svc.list_repos()),
        "anvil_repo_create" => to_val(svc.create_repo(
            s("name")?,
            opt_nonempty_str(args, "default_branch")?.unwrap_or("main"),
            actor,
        )),
        "anvil_issues_list" => to_val(svc.list_issues(s("repo")?, opt_bool(args, "open")?.unwrap_or(true))),
        "anvil_issue_get" => {
            let (repo, n) = (s("repo")?, u("number")?);
            Ok(json!({ "issue": svc.get_issue(repo, n)?, "comments": svc.list_comments(repo, n)? }))
        }
        "anvil_issue_create" => {
            let labels = opt_str_vec(args, "labels")?.unwrap_or_default();
            to_val(svc.create_issue(s("repo")?, s("title")?, o("body")?.unwrap_or(""), &labels, actor))
        }
        "anvil_issue_update" => {
            let labels = opt_str_vec(args, "labels")?;
            to_val(svc.update_issue(
                s("repo")?,
                u("number")?,
                o("title")?,
                o("body")?,
                o("state")?,
                labels.as_deref(),
                actor,
            ))
        }
        "anvil_issue_comment" => to_val(svc.add_comment(s("repo")?, u("number")?, actor, s("body")?)),
        _ => call_pr_ops_tool(svc, actor, name, args),
    }
}

fn call_pr_ops_tool(svc: &AnvilService, actor: &str, name: &str, args: &Value) -> Result<Value> {
    let s = |k| req_str(args, k);
    let u = |k| req_u64(args, k);
    let o = |k| opt_str(args, k);
    match name {
        "anvil_prs_list" => to_val(svc.list_prs(s("repo")?, opt_bool(args, "open")?.unwrap_or(true))),
        "anvil_pr_create" => to_val(svc.create_pr(
            s("repo")?,
            opt_u64(args, "issue")?,
            s("head_branch")?,
            opt_nonempty_str(args, "base_branch")?.unwrap_or("staging"),
            s("title")?,
            o("body")?.unwrap_or(""),
            opt_bool(args, "draft")?.unwrap_or(false),
            actor,
        )),
        "anvil_pr_update" => to_val(svc.update_pr(
            s("repo")?,
            u("number")?,
            o("title")?,
            o("body")?,
            opt_bool(args, "draft")?,
            o("state")?,
            actor,
        )),
        "anvil_pr_diff" => Ok(json!({ "diff": svc.pr_diff(s("repo")?, u("number")?)? })),
        "anvil_pr_merge" => to_val(svc.merge_pr(
            s("repo")?,
            u("number")?,
            opt_bool(args, "allow_main")?.unwrap_or(false),
            actor,
        )),
        "anvil_checks_list" => to_val(svc.list_checks(s("repo")?, s("sha")?)),
        "anvil_check_set" => to_val(svc.set_check(
            s("repo")?,
            s("sha")?,
            s("name")?,
            s("state")?,
            o("summary")?.unwrap_or(""),
            actor,
        )),
        "anvil_mirror_push" => Ok(json!({
            "sha": svc.mirror_push(
                s("repo")?,
                s("remote_url")?,
                opt_nonempty_str(args, "branch")?.unwrap_or("main"),
                opt_bool(args, "leak_check")?.unwrap_or(true),
                actor,
            )?
        })),
        other => anyhow::bail!("unknown tool `{other}`"),
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Access {
    Read,
    Write,
}

fn is_write_call(req: &RpcRequest) -> bool {
    let name = req.params.get("name").and_then(Value::as_str);
    req.method == "tools/call"
        && TOOLS
            .iter()
            .any(|&(tool, access, ..)| access == Access::Write && name == Some(tool))
}

const TOOLS: &[(&str, Access, &str, &str)] = &[
    (
        "anvil_repos_list",
        Access::Read,
        "List all bare git repositories hosted by Anvil with open issue/PR counts.",
        "",
    ),
    (
        "anvil_repo_create",
        Access::Write,
        "Initialize a new bare git repository in Anvil.",
        "name*:s default_branch:s",
    ),
    (
        "anvil_issues_list",
        Access::Read,
        "List issues for a repository.",
        "repo*:s open:b",
    ),
    (
        "anvil_issue_get",
        Access::Read,
        "Get an issue and all its comments.",
        "repo*:s number*:i",
    ),
    (
        "anvil_issue_create",
        Access::Write,
        "Create a new issue.",
        "repo*:s title*:s body:s labels:S",
    ),
    (
        "anvil_issue_update",
        Access::Write,
        "Update issue title, body, state (open/closed), or labels.",
        "repo*:s number*:i title:s body:s state:s labels:S",
    ),
    (
        "anvil_issue_comment",
        Access::Write,
        "Post a comment on an issue or PR.",
        "repo*:s number*:i body*:s",
    ),
    (
        "anvil_prs_list",
        Access::Read,
        "List pull requests for a repository.",
        "repo*:s open:b",
    ),
    (
        "anvil_pr_create",
        Access::Write,
        "Open a pull request from a pushed branch.",
        "repo*:s issue:i head_branch*:s base_branch:s title*:s body:s draft:b",
    ),
    (
        "anvil_pr_update",
        Access::Write,
        "Edit a pull request's title, body, and/or draft status, or close or reopen it with state (open/closed); at least one is required. A merged PR cannot be changed.",
        "repo*:s number*:i title:s body:s draft:b state:s",
    ),
    (
        "anvil_pr_diff",
        Access::Read,
        "Get unified git diff for a pull request.",
        "repo*:s number*:i",
    ),
    (
        "anvil_pr_merge",
        Access::Write,
        "Merge an open, non-draft pull request into its base branch (refuses draft PRs, and main/master unless allow_main=true).",
        "repo*:s number*:i allow_main:b",
    ),
    (
        "anvil_checks_list",
        Access::Read,
        "List check runs for a commit, given its full or abbreviated SHA.",
        "repo*:s sha*:s",
    ),
    (
        "anvil_check_set",
        Access::Write,
        "Record a check (state pending, pass or fail only) on an existing commit; an abbreviated SHA is resolved to the full one.",
        "repo*:s sha*:s name*:s state*:s summary:s",
    ),
    (
        "anvil_mirror_push",
        Access::Write,
        "Mirror a branch to an external git remote with pre-push secret leak scan.",
        "repo*:s remote_url*:s branch:s leak_check:b",
    ),
];

fn tool_def(&(name, _, description, spec): &(&str, Access, &str, &str)) -> Value {
    let mut props = serde_json::Map::new();
    let mut required = Vec::new();
    for field in spec.split_whitespace() {
        let Some((raw_key, code)) = field.split_once(':') else {
            continue;
        };
        let (key, req) = raw_key.strip_suffix('*').map_or((raw_key, false), |k| (k, true));
        let prop = match code {
            "i" => json!({"type": "integer"}),
            "b" => json!({"type": "boolean"}),
            "S" => json!({"type": "array", "items": {"type": "string"}}),
            _ => json!({"type": "string"}),
        };
        props.insert(key.to_string(), prop);
        if req {
            required.push(Value::String(key.to_string()));
        }
    }
    let mut schema = serde_json::Map::new();
    schema.insert("type".to_string(), Value::String("object".to_string()));
    if !required.is_empty() {
        schema.insert("required".to_string(), Value::Array(required));
    }
    schema.insert("properties".to_string(), Value::Object(props));
    json!({ "name": name, "description": description, "inputSchema": Value::Object(schema) })
}

#[must_use]
pub(crate) fn tool_definitions() -> Vec<Value> {
    TOOLS.iter().map(tool_def).collect()
}
