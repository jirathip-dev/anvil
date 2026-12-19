//! Read-only git browsing endpoints under `/api/v1/repos/{repo}/…`, backed by `anvil_core::browse`, plus the
//! per-commit cached code stats endpoint (`/stats/{ref}`).

use crate::api::{ApiError, AppState};
use anvil_core::browse::{self, BrowseError, DEFAULT_LOG_LIMIT};
use anvil_core::search;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Arc;

pub(crate) fn router() -> Router<AppState> {
    Router::new()
        .route("/api/v1/repos/{repo}/branches", get(branches))
        .route("/api/v1/repos/{repo}/tree/{*rest}", get(tree))
        .route("/api/v1/repos/{repo}/blob/{*rest}", get(blob))
        .route("/api/v1/repos/{repo}/commits/{*git_ref}", get(commits))
        .route("/api/v1/repos/{repo}/commit/{sha}", get(commit))
        .route("/api/v1/repos/{repo}/compare/{*spec}", get(compare))
        .route("/api/v1/repos/{repo}/search", get(search_repo))
        .route("/api/v1/search", get(search_all))
        .route("/api/v1/repos/{repo}/stats", get(stats_default))
        .route("/api/v1/repos/{repo}/stats/{*git_ref}", get(stats))
}

impl From<BrowseError> for ApiError {
    fn from(e: BrowseError) -> Self {
        let code = match e {
            BrowseError::Invalid(_) => StatusCode::BAD_REQUEST,
            BrowseError::NotFound(_) => StatusCode::NOT_FOUND,
            BrowseError::Git(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        Self(code, e.to_string())
    }
}

/// Run a blocking git browse call off the async runtime and serialise its result.
async fn run<T, F>(st: &AppState, f: F) -> Result<Json<Value>, ApiError>
where
    T: Serialize,
    F: FnOnce(PathBuf) -> Result<T, BrowseError> + Send + 'static,
    T: Send + 'static,
{
    let forge_dir = st.service.forge_dir.clone();
    let out = tokio::task::spawn_blocking(move || f(forge_dir))
        .await
        .map_err(ApiError::internal)??;
    Ok(Json(serde_json::to_value(out).map_err(ApiError::internal)?))
}

async fn branches(State(st): State<AppState>, Path(repo): Path<String>) -> Result<Json<Value>, ApiError> {
    run(&st, move |fd| browse::list_branches(&fd, &repo)).await
}

async fn tree(State(st): State<AppState>, Path((repo, rest)): Path<(String, String)>) -> Result<Json<Value>, ApiError> {
    run(&st, move |fd| browse::tree(&fd, &repo, &rest)).await
}

async fn blob(State(st): State<AppState>, Path((repo, rest)): Path<(String, String)>) -> Result<Json<Value>, ApiError> {
    run(&st, move |fd| browse::blob(&fd, &repo, &rest)).await
}

#[derive(Deserialize)]
struct LogQuery {
    limit: Option<usize>,
    skip: Option<usize>,
}

async fn commits(
    State(st): State<AppState>,
    Path((repo, git_ref)): Path<(String, String)>,
    Query(q): Query<LogQuery>,
) -> Result<Json<Value>, ApiError> {
    let limit = q.limit.unwrap_or(DEFAULT_LOG_LIMIT);
    let skip = q.skip.unwrap_or(0);
    run(&st, move |fd| browse::commits(&fd, &repo, &git_ref, limit, skip)).await
}

async fn commit(
    State(st): State<AppState>,
    Path((repo, sha)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    run(&st, move |fd| browse::commit(&fd, &repo, &sha)).await
}

async fn compare(
    State(st): State<AppState>,
    Path((repo, spec)): Path<(String, String)>,
    Query(q): Query<LogQuery>,
) -> Result<Json<Value>, ApiError> {
    let limit = q.limit.unwrap_or(browse::MAX_LOG_LIMIT);
    run(&st, move |fd| browse::compare(&fd, &repo, &spec, limit)).await
}

#[derive(Deserialize)]
struct SearchQuery {
    #[serde(default)]
    q: String,
    #[serde(rename = "ref")]
    git_ref: Option<String>,
    limit: Option<usize>,
}

/// `?q=&ref=&limit=`: filenames and content of one repo at `ref` (default branch when absent).
async fn search_repo(
    State(st): State<AppState>,
    Path(repo): Path<String>,
    Query(q): Query<SearchQuery>,
) -> Result<Json<Value>, ApiError> {
    run(&st, move |fd| {
        search::search_repo(&fd, &repo, &q.q, q.git_ref.as_deref(), q.limit)
    })
    .await
}

/// `?q=&limit=`: filenames and content across every hosted repo at its default branch.
async fn search_all(State(st): State<AppState>, Query(q): Query<SearchQuery>) -> Result<Json<Value>, ApiError> {
    run(&st, move |fd| search::search_all(&fd, &q.q, q.limit)).await
}

/// Code stats for `git_ref`, or the repo's default branch when `None`; cached per commit in the service.
async fn repo_stats(st: &AppState, repo: String, git_ref: Option<String>) -> Result<Json<Value>, ApiError> {
    let service = Arc::clone(&st.service);
    let out = tokio::task::spawn_blocking(move || service.repo_stats(&repo, git_ref.as_deref()))
        .await
        .map_err(ApiError::internal)??;
    Ok(Json(serde_json::to_value(out).map_err(ApiError::internal)?))
}

async fn stats_default(State(st): State<AppState>, Path(repo): Path<String>) -> Result<Json<Value>, ApiError> {
    repo_stats(&st, repo, None).await
}

async fn stats(
    State(st): State<AppState>,
    Path((repo, git_ref)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    repo_stats(&st, repo, Some(git_ref)).await
}
