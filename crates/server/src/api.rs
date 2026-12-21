use anvil_core::{AnvilService, DraftMergeError, PrLockBusyError};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast;
use tokio_stream::wrappers::BroadcastStream;
use tokio_stream::StreamExt;

#[derive(Clone)]
pub struct AppState {
    pub service: Arc<AnvilService>,
    pub events_tx: broadcast::Sender<()>,
}

impl AppState {
    pub(crate) fn notify(&self) {
        drop(self.events_tx.send(()));
    }
}

pub struct ApiError(pub StatusCode, pub String);

impl ApiError {
    #[must_use]
    pub fn internal(err: impl std::fmt::Display) -> Self {
        Self(StatusCode::INTERNAL_SERVER_ERROR, err.to_string())
    }
    #[must_use]
    pub(crate) fn not_found(err: impl std::fmt::Display) -> Self {
        Self(StatusCode::NOT_FOUND, err.to_string())
    }
    #[must_use]
    pub fn bad_request(err: impl std::fmt::Display) -> Self {
        Self(StatusCode::BAD_REQUEST, err.to_string())
    }
    #[must_use]
    fn conflict(err: impl std::fmt::Display) -> Self {
        Self(StatusCode::CONFLICT, err.to_string())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/v1/health", get(health))
        .route("/api/v1/repos", get(repos_list).post(repo_create))
        .route(
            "/api/v1/repos/{repo}/protection",
            get(protection_get).patch(protection_update),
        )
        .route("/api/v1/repos/{repo}/issues", get(issues_list).post(issue_create))
        .route(
            "/api/v1/repos/{repo}/issues/{number}",
            get(issue_get).patch(issue_update),
        )
        .route(
            "/api/v1/repos/{repo}/issues/{number}/comments",
            get(comments_list).post(comment_create),
        )
        .route("/api/v1/repos/{repo}/prs", get(prs_list).post(pr_create))
        .route("/api/v1/repos/{repo}/prs/{number}", get(pr_get).patch(pr_update))
        .route("/api/v1/repos/{repo}/prs/{number}/diff", get(pr_diff))
        .route(
            "/api/v1/repos/{repo}/prs/{number}/comments",
            get(pr_comments_list).post(pr_comment_create),
        )
        .route("/api/v1/repos/{repo}/prs/{number}/merge", post(pr_merge))
        .route("/api/v1/repos/{repo}/checks/{sha}", get(checks_list).post(check_set))
        .route("/api/v1/repos/{repo}/mirror", post(mirror_push))
        .route("/api/v1/webhooks", get(webhooks_list).post(webhook_add))
        .route("/api/v1/webhooks/{id}", delete(webhook_remove))
        .route("/api/v1/events", get(events_list))
        .route("/api/v1/stream", get(stream))
}

async fn health() -> Json<Value> {
    Json(json!({ "ok": true, "service": "anvil" }))
}

async fn repos_list(State(st): State<AppState>) -> Result<Json<Value>, ApiError> {
    let svc = Arc::clone(&st.service);
    let repos = tokio::task::spawn_blocking(move || svc.list_repos())
        .await
        .map_err(ApiError::internal)?
        .map_err(ApiError::internal)?;
    Ok(Json(serde_json::to_value(repos).map_err(ApiError::internal)?))
}

#[derive(Deserialize)]
struct RepoCreateBody {
    name: String,
    #[serde(default = "default_main")]
    default_branch: String,
    actor: Option<String>,
}

fn default_main() -> String {
    "main".into()
}

async fn repo_create(State(st): State<AppState>, Json(body): Json<RepoCreateBody>) -> Result<Json<Value>, ApiError> {
    let svc = Arc::clone(&st.service);
    let actor = body.actor.unwrap_or_else(|| "http".into());
    let repo = tokio::task::spawn_blocking(move || svc.create_repo(&body.name, &body.default_branch, &actor))
        .await
        .map_err(ApiError::internal)?
        .map_err(ApiError::bad_request)?;
    st.notify();
    Ok(Json(serde_json::to_value(repo).map_err(ApiError::internal)?))
}

/// 404 unless `repo` is an existing bare repo.
fn require_repo(st: &AppState, repo: &str) -> Result<(), ApiError> {
    if st.service.repo_exists(repo) {
        Ok(())
    } else {
        Err(ApiError::not_found(format!("repo `{repo}` not found")))
    }
}

/// 404 unless PR `number` exists in `repo`; a lookup failure is a 500, never a 400.
fn require_pr(st: &AppState, repo: &str, number: u64) -> Result<(), ApiError> {
    require_repo(st, repo)?;
    if st.service.pr_exists(repo, number).map_err(ApiError::internal)? {
        Ok(())
    } else {
        Err(ApiError::not_found(format!("PR {repo} #{number} not found")))
    }
}

async fn protection_get(State(st): State<AppState>, Path(repo): Path<String>) -> Result<Json<Value>, ApiError> {
    require_repo(&st, &repo)?;
    let item = st.service.get_protection(&repo).map_err(ApiError::internal)?;
    Ok(Json(serde_json::to_value(item).map_err(ApiError::internal)?))
}

#[derive(Deserialize)]
struct ProtectionBody {
    protected_branches: Option<Vec<String>>,
    require_checks: Option<Vec<String>>,
    reject_co_authored_by: Option<bool>,
    actor: Option<String>,
}

async fn protection_update(
    State(st): State<AppState>,
    Path(repo): Path<String>,
    Json(body): Json<ProtectionBody>,
) -> Result<Json<Value>, ApiError> {
    require_repo(&st, &repo)?;
    AnvilService::validate_protection(
        body.protected_branches.as_deref().unwrap_or_default(),
        body.require_checks.as_deref().unwrap_or_default(),
    )
    .map_err(ApiError::bad_request)?;
    let svc = Arc::clone(&st.service);
    let actor = body.actor.unwrap_or_else(|| "http".into());
    let item = tokio::task::spawn_blocking(move || {
        svc.set_protection(
            &repo,
            body.protected_branches.as_deref(),
            body.require_checks.as_deref(),
            body.reject_co_authored_by,
            &actor,
        )
    })
    .await
    .map_err(ApiError::internal)?
    .map_err(ApiError::internal)?;
    st.notify();
    Ok(Json(serde_json::to_value(item).map_err(ApiError::internal)?))
}

#[derive(Deserialize)]
struct OpenFilter {
    open: Option<bool>,
}

async fn issues_list(
    State(st): State<AppState>,
    Path(repo): Path<String>,
    Query(q): Query<OpenFilter>,
) -> Result<Json<Value>, ApiError> {
    let items = st
        .service
        .list_issues(&repo, q.open.unwrap_or(true))
        .map_err(ApiError::bad_request)?;
    Ok(Json(serde_json::to_value(items).map_err(ApiError::internal)?))
}

async fn issue_get(
    State(st): State<AppState>,
    Path((repo, number)): Path<(String, u64)>,
) -> Result<Json<Value>, ApiError> {
    let item = st.service.get_issue(&repo, number).map_err(ApiError::bad_request)?;
    Ok(Json(serde_json::to_value(item).map_err(ApiError::internal)?))
}

#[derive(Deserialize)]
struct IssueCreateBody {
    title: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    labels: Vec<String>,
    actor: Option<String>,
}

async fn issue_create(
    State(st): State<AppState>,
    Path(repo): Path<String>,
    Json(body): Json<IssueCreateBody>,
) -> Result<Json<Value>, ApiError> {
    let actor = body.actor.as_deref().unwrap_or("http");
    let item = st
        .service
        .create_issue(&repo, &body.title, &body.body, &body.labels, actor)
        .map_err(ApiError::bad_request)?;
    st.notify();
    Ok(Json(serde_json::to_value(item).map_err(ApiError::internal)?))
}

#[derive(Deserialize)]
struct IssueUpdateBody {
    title: Option<String>,
    body: Option<String>,
    state: Option<String>,
    labels: Option<Vec<String>>,
    actor: Option<String>,
}

async fn issue_update(
    State(st): State<AppState>,
    Path((repo, number)): Path<(String, u64)>,
    Json(body): Json<IssueUpdateBody>,
) -> Result<Json<Value>, ApiError> {
    let actor = body.actor.as_deref().unwrap_or("http");
    let item = st
        .service
        .update_issue(
            &repo,
            number,
            body.title.as_deref(),
            body.body.as_deref(),
            body.state.as_deref(),
            body.labels.as_deref(),
            actor,
        )
        .map_err(ApiError::bad_request)?;
    st.notify();
    Ok(Json(serde_json::to_value(item).map_err(ApiError::internal)?))
}

async fn comments_list(
    State(st): State<AppState>,
    Path((repo, number)): Path<(String, u64)>,
) -> Result<Json<Value>, ApiError> {
    let items = st.service.list_comments(&repo, number).map_err(ApiError::bad_request)?;
    Ok(Json(serde_json::to_value(items).map_err(ApiError::internal)?))
}

#[derive(Deserialize)]
struct CommentBody {
    author: Option<String>,
    body: String,
}

async fn comment_create(
    State(st): State<AppState>,
    Path((repo, number)): Path<(String, u64)>,
    Json(body): Json<CommentBody>,
) -> Result<Json<Value>, ApiError> {
    let author = body.author.as_deref().unwrap_or("http");
    let item = st
        .service
        .add_comment(&repo, number, author, &body.body)
        .map_err(ApiError::bad_request)?;
    st.notify();
    Ok(Json(serde_json::to_value(item).map_err(ApiError::internal)?))
}

async fn pr_comments_list(
    State(st): State<AppState>,
    Path((repo, number)): Path<(String, u64)>,
) -> Result<Json<Value>, ApiError> {
    require_pr(&st, &repo, number)?;
    let items = st.service.list_pr_comments(&repo, number).map_err(ApiError::internal)?;
    Ok(Json(serde_json::to_value(items).map_err(ApiError::internal)?))
}

#[derive(Deserialize)]
struct PrCommentBody {
    author: Option<String>,
    body: String,
    /// With `line` (and optionally `side`, default `"new"`): anchor the comment to one diff line.
    file_path: Option<String>,
    line: Option<u64>,
    side: Option<String>,
}

async fn pr_comment_create(
    State(st): State<AppState>,
    Path((repo, number)): Path<(String, u64)>,
    Json(body): Json<PrCommentBody>,
) -> Result<Json<Value>, ApiError> {
    require_pr(&st, &repo, number)?;
    let anchor = AnvilService::line_anchor(body.file_path.as_deref(), body.line, body.side.as_deref())
        .map_err(ApiError::bad_request)?;
    let author = body.author.as_deref().unwrap_or("http");
    let item = st
        .service
        .add_pr_comment(&repo, number, author, &body.body, anchor.as_ref())
        .map_err(ApiError::bad_request)?;
    st.notify();
    Ok(Json(serde_json::to_value(item).map_err(ApiError::internal)?))
}

async fn prs_list(
    State(st): State<AppState>,
    Path(repo): Path<String>,
    Query(q): Query<OpenFilter>,
) -> Result<Json<Value>, ApiError> {
    let items = st
        .service
        .list_prs(&repo, q.open.unwrap_or(true))
        .map_err(ApiError::bad_request)?;
    Ok(Json(serde_json::to_value(items).map_err(ApiError::internal)?))
}

async fn pr_get(
    State(st): State<AppState>,
    Path((repo, number)): Path<(String, u64)>,
) -> Result<Json<Value>, ApiError> {
    let item = st.service.get_pr(&repo, number).map_err(ApiError::bad_request)?;
    Ok(Json(serde_json::to_value(item).map_err(ApiError::internal)?))
}

#[derive(Deserialize)]
struct PrCreateBody {
    issue: Option<u64>,
    head_branch: String,
    base_branch: String,
    title: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    draft: bool,
    actor: Option<String>,
}

async fn pr_create(
    State(st): State<AppState>,
    Path(repo): Path<String>,
    Json(body): Json<PrCreateBody>,
) -> Result<Json<Value>, ApiError> {
    let svc = Arc::clone(&st.service);
    let actor = body.actor.unwrap_or_else(|| "http".into());
    let pr = tokio::task::spawn_blocking(move || {
        svc.create_pr(
            &repo,
            body.issue,
            &body.head_branch,
            &body.base_branch,
            &body.title,
            &body.body,
            body.draft,
            &actor,
        )
    })
    .await
    .map_err(ApiError::internal)?
    .map_err(ApiError::bad_request)?;
    st.notify();
    Ok(Json(serde_json::to_value(pr).map_err(ApiError::internal)?))
}

#[derive(Deserialize)]
struct PrUpdateBody {
    title: Option<String>,
    body: Option<String>,
    draft: Option<bool>,
    actor: Option<String>,
}

async fn pr_update(
    State(st): State<AppState>,
    Path((repo, number)): Path<(String, u64)>,
    Json(body): Json<PrUpdateBody>,
) -> Result<Json<Value>, ApiError> {
    AnvilService::validate_pr_update(body.title.as_deref(), body.body.as_deref(), body.draft)
        .map_err(ApiError::bad_request)?;
    require_pr(&st, &repo, number)?;
    let svc = Arc::clone(&st.service);
    let actor = body.actor.unwrap_or_else(|| "http".into());
    let pr = tokio::task::spawn_blocking(move || {
        svc.update_pr(
            &repo,
            number,
            body.title.as_deref(),
            body.body.as_deref(),
            body.draft,
            &actor,
        )
    })
    .await
    .map_err(ApiError::internal)?
    .map_err(|err| {
        if err.is::<PrLockBusyError>() {
            ApiError::conflict(err)
        } else {
            ApiError::bad_request(err)
        }
    })?;
    st.notify();
    Ok(Json(serde_json::to_value(pr).map_err(ApiError::internal)?))
}

async fn pr_diff(
    State(st): State<AppState>,
    Path((repo, number)): Path<(String, u64)>,
) -> Result<Json<Value>, ApiError> {
    let svc = Arc::clone(&st.service);
    let diff = tokio::task::spawn_blocking(move || svc.pr_diff(&repo, number))
        .await
        .map_err(ApiError::internal)?
        .map_err(ApiError::bad_request)?;
    Ok(Json(json!({ "diff": diff })))
}

#[derive(Deserialize, Default)]
struct PrMergeBody {
    #[serde(default)]
    allow_main: bool,
    actor: Option<String>,
}

async fn pr_merge(
    State(st): State<AppState>,
    Path((repo, number)): Path<(String, u64)>,
    body: Option<Json<PrMergeBody>>,
) -> Result<Json<Value>, ApiError> {
    let b = body.map_or_default(|j| j.0);
    let actor = b.actor.unwrap_or_else(|| "http".into());
    let svc = Arc::clone(&st.service);
    let pr = tokio::task::spawn_blocking(move || svc.merge_pr(&repo, number, b.allow_main, &actor))
        .await
        .map_err(ApiError::internal)?
        .map_err(|err| {
            if err.is::<DraftMergeError>() || err.is::<PrLockBusyError>() {
                ApiError::conflict(err)
            } else {
                ApiError::bad_request(err)
            }
        })?;
    st.notify();
    Ok(Json(serde_json::to_value(pr).map_err(ApiError::internal)?))
}

async fn checks_list(
    State(st): State<AppState>,
    Path((repo, sha)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let items = st.service.list_checks(&repo, &sha).map_err(ApiError::bad_request)?;
    Ok(Json(serde_json::to_value(items).map_err(ApiError::internal)?))
}

#[derive(Deserialize)]
struct CheckSetBody {
    name: String,
    state: String,
    #[serde(default)]
    summary: String,
    actor: Option<String>,
}

async fn check_set(
    State(st): State<AppState>,
    Path((repo, sha)): Path<(String, String)>,
    Json(body): Json<CheckSetBody>,
) -> Result<Json<Value>, ApiError> {
    let actor = body.actor.as_deref().unwrap_or("http");
    let run = st
        .service
        .set_check(&repo, &sha, &body.name, &body.state, &body.summary, actor)
        .map_err(ApiError::bad_request)?;
    st.notify();
    Ok(Json(serde_json::to_value(run).map_err(ApiError::internal)?))
}

#[derive(Deserialize)]
struct MirrorBody {
    remote_url: String,
    #[serde(default = "default_main")]
    branch: String,
    #[serde(default = "default_true")]
    leak_check: bool,
    actor: Option<String>,
}

fn default_true() -> bool {
    true
}

async fn mirror_push(
    State(st): State<AppState>,
    Path(repo): Path<String>,
    Json(body): Json<MirrorBody>,
) -> Result<Json<Value>, ApiError> {
    let svc = Arc::clone(&st.service);
    let actor = body.actor.unwrap_or_else(|| "http".into());
    let sha = tokio::task::spawn_blocking(move || {
        svc.mirror_push(&repo, &body.remote_url, &body.branch, body.leak_check, &actor)
    })
    .await
    .map_err(ApiError::internal)?
    .map_err(ApiError::bad_request)?;
    st.notify();
    Ok(Json(json!({ "sha": sha })))
}

async fn webhooks_list(State(st): State<AppState>) -> Result<Json<Value>, ApiError> {
    let items = st.service.list_webhooks().map_err(ApiError::internal)?;
    Ok(Json(serde_json::to_value(items).map_err(ApiError::internal)?))
}

#[derive(Deserialize)]
struct WebhookBody {
    url: String,
    repo: Option<String>,
    #[serde(default)]
    events: Vec<String>,
    #[serde(default)]
    secret: String,
}

async fn webhook_add(State(st): State<AppState>, Json(body): Json<WebhookBody>) -> Result<Json<Value>, ApiError> {
    let sub = st
        .service
        .add_webhook(&body.url, body.repo.as_deref(), &body.events, &body.secret)
        .map_err(ApiError::bad_request)?;
    Ok(Json(serde_json::to_value(sub).map_err(ApiError::internal)?))
}

async fn webhook_remove(State(st): State<AppState>, Path(id): Path<i64>) -> Result<Json<Value>, ApiError> {
    let removed = st.service.remove_webhook(id).map_err(ApiError::internal)?;
    Ok(Json(json!({ "removed": removed })))
}

#[derive(Deserialize)]
struct EventsQuery {
    repo: Option<String>,
    limit: Option<usize>,
}

async fn events_list(State(st): State<AppState>, Query(q): Query<EventsQuery>) -> Result<Json<Value>, ApiError> {
    let evs = st
        .service
        .recent_events(q.repo.as_deref(), q.limit.unwrap_or(60))
        .map_err(ApiError::internal)?;
    Ok(Json(serde_json::to_value(evs).map_err(ApiError::internal)?))
}

async fn stream(State(st): State<AppState>) -> Sse<impl tokio_stream::Stream<Item = Result<Event, Infallible>>> {
    let rx = st.events_tx.subscribe();
    let initial = tokio_stream::once(Ok(Event::default().event("update").data("init")));
    let updates = BroadcastStream::new(rx).filter_map(|res| match res {
        Ok(()) => Some(Ok(Event::default().event("update").data("tick"))),
        Err(_) => None,
    });
    Sse::new(initial.chain(updates)).keep_alive(KeepAlive::new().interval(Duration::from_secs(15)).text("ping"))
}
