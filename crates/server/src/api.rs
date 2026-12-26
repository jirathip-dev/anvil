use anvil_core::browse::BrowseError;
use anvil_core::model::{
    BranchProtection, CheckRun, FailingPr, ForgeEvent, ImportIssue, ImportPr, ImportRequest, ImportSummary, Issue,
    IssueComment, PullRequest, RepoInfo, WebhookSub,
};
use anvil_core::protect::{WeakeningRefused, OWNER_TOKEN_HEADER};
use anvil_core::{AnvilService, DraftMergeError, DuplicatePrError, PrLockBusyError, ProtectionChange};
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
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
pub(crate) struct AppState {
    pub(crate) service: Arc<AnvilService>,
    pub(crate) events_tx: broadcast::Sender<()>,
}

impl AppState {
    pub(crate) fn notify(&self) {
        drop(self.events_tx.send(()));
    }
}

pub(crate) struct ApiError(pub(crate) StatusCode, pub(crate) String);

impl ApiError {
    #[must_use]
    pub(crate) fn internal(err: impl std::fmt::Display) -> Self {
        Self(StatusCode::INTERNAL_SERVER_ERROR, err.to_string())
    }
    #[must_use]
    pub(crate) fn not_found(err: impl std::fmt::Display) -> Self {
        Self(StatusCode::NOT_FOUND, err.to_string())
    }
    #[must_use]
    pub(crate) fn bad_request(err: impl std::fmt::Display) -> Self {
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

type ApiJson<T> = Result<Json<T>, ApiError>;

const FEATURES: [&str; 11] = [
    "repos",
    "issues",
    "prs",
    "checks",
    "events",
    "stream",
    "browse",
    "protection",
    "stats",
    "raw",
    "failing_prs",
];

pub(crate) fn router(import_limit: usize) -> Router<AppState> {
    let repo_routes = Router::new()
        .route("/protection", get(protection_get).patch(protection_update))
        .route("/issues", get(issues_list).post(issue_create))
        .route("/issues/{number}", get(issue_get).patch(issue_update))
        .route("/issues/{number}/comments", get(comments_list).post(comment_create))
        .route("/prs", get(prs_list).post(pr_create))
        .route("/prs/{number}", get(pr_get).patch(pr_update))
        .route("/prs/{number}/diff", get(pr_diff))
        .route("/prs/{number}/comments", get(pr_comments_list).post(pr_comment_create))
        .route("/prs/{number}/merge", post(pr_merge))
        .route("/prs/{number}/merge-reviewed", post(pr_merge_reviewed))
        .route("/checks/{sha}", get(checks_list).post(check_set))
        .route("/mirror", post(mirror_push))
        .route(
            "/import",
            post(history_import).layer(DefaultBodyLimit::max(import_limit)),
        );

    Router::new().nest(
        "/api/v1",
        Router::new()
            .route("/health", get(health))
            .route("/repos", get(repos_list).post(repo_create))
            .nest("/repos/{repo}", repo_routes)
            .route("/prs/failing", get(prs_failing))
            .route("/webhooks", get(webhooks_list).post(webhook_add))
            .route("/webhooks/{id}", delete(webhook_remove))
            .route("/events", get(events_list))
            .route("/stream", get(stream)),
    )
}

fn missing(err: &anyhow::Error) -> Option<ApiError> {
    let not_found = err.is::<anvil_core::git::RepoNotFound>()
        || matches!(err.downcast_ref::<BrowseError>(), Some(BrowseError::NotFound(_)));
    not_found.then(|| ApiError::not_found(err))
}

fn ok_json<T>(res: anyhow::Result<T>) -> ApiJson<T> {
    res.map(Json)
        .map_err(|err| missing(&err).unwrap_or_else(|| ApiError::bad_request(err)))
}

fn ok_internal<T>(res: anyhow::Result<T>) -> ApiJson<T> {
    res.map(Json)
        .map_err(|err| missing(&err).unwrap_or_else(|| ApiError::internal(err)))
}

fn notify_json<T>(st: &AppState, res: anyhow::Result<T>) -> ApiJson<T> {
    let out = ok_json(res)?;
    st.notify();
    Ok(out)
}

async fn blocking<T, F>(st: &AppState, f: F) -> Result<T, ApiError>
where
    F: FnOnce(Arc<AnvilService>) -> Result<T, ApiError> + Send + 'static,
    T: Send + 'static,
{
    let svc = Arc::clone(&st.service);
    tokio::task::spawn_blocking(move || f(svc))
        .await
        .map_err(ApiError::internal)?
}

fn pr_error(err: &anyhow::Error) -> ApiError {
    if let Some(not_found) = missing(err) {
        return not_found;
    }
    let conflict = err.is::<DraftMergeError>()
        || err.is::<DuplicatePrError>()
        || err.is::<PrLockBusyError>()
        || err.is::<anvil_core::git::HeadChanged>()
        || err.is::<anvil_core::git::BaseMoved>();
    let msg = format!("{err:#}");
    if conflict {
        ApiError::conflict(msg)
    } else {
        ApiError::bad_request(msg)
    }
}

async fn blocking_notify<T, F>(st: &AppState, f: F) -> ApiJson<T>
where
    F: FnOnce(Arc<AnvilService>) -> anyhow::Result<T> + Send + 'static,
    T: Send + 'static,
{
    let out = blocking(st, move |svc| f(svc).map_err(|err| pr_error(&err))).await?;
    st.notify();
    Ok(Json(out))
}

fn require_repo(st: &AppState, repo: &str) -> Result<(), ApiError> {
    st.service
        .repo_exists(repo)
        .then_some(())
        .ok_or_else(|| ApiError::not_found(format!("repo `{repo}` not found")))
}

fn require_pr(st: &AppState, repo: &str, number: u64) -> Result<(), ApiError> {
    require_repo(st, repo)?;
    st.service
        .pr_exists(repo, number)
        .map_err(ApiError::internal)?
        .then_some(())
        .ok_or_else(|| ApiError::not_found(format!("PR {repo} #{number} not found")))
}

fn default_main() -> String {
    "main".into()
}

fn default_true() -> bool {
    true
}

fn actor_or_http(actor: Option<String>) -> String {
    actor.unwrap_or_else(|| "http".into())
}

async fn health() -> Json<Value> {
    Json(json!({ "ok": true, "service": "anvil", "features": FEATURES }))
}

async fn repos_list(State(st): State<AppState>) -> ApiJson<Vec<RepoInfo>> {
    Ok(Json(
        blocking(&st, |svc| svc.list_repos().map_err(ApiError::internal)).await?,
    ))
}

#[derive(Deserialize)]
struct RepoCreateBody {
    name: String,
    #[serde(default = "default_main")]
    default_branch: String,
    actor: Option<String>,
}

async fn repo_create(State(st): State<AppState>, Json(b): Json<RepoCreateBody>) -> ApiJson<RepoInfo> {
    let actor = actor_or_http(b.actor);
    blocking_notify(&st, move |svc| svc.create_repo(&b.name, &b.default_branch, &actor)).await
}

async fn protection_get(State(st): State<AppState>, Path(repo): Path<String>) -> ApiJson<BranchProtection> {
    require_repo(&st, &repo)?;
    ok_internal(st.service.get_protection(&repo))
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
    headers: HeaderMap,
    Json(b): Json<ProtectionBody>,
) -> ApiJson<BranchProtection> {
    require_repo(&st, &repo)?;
    AnvilService::validate_protection(
        b.protected_branches.as_deref().unwrap_or_default(),
        b.require_checks.as_deref().unwrap_or_default(),
    )
    .map_err(ApiError::bad_request)?;
    let actor = actor_or_http(b.actor);
    let owner_token = headers
        .get(OWNER_TOKEN_HEADER)
        .map(|value| value.to_str().unwrap_or_default().to_owned());
    let out = blocking(&st, move |svc| {
        let change = ProtectionChange {
            protected_branches: b.protected_branches.as_deref(),
            require_checks: b.require_checks.as_deref(),
            reject_co_authored_by: b.reject_co_authored_by,
        };
        svc.set_protection_with_token(&repo, &change, owner_token.as_deref(), &actor)
            .map_err(|err| {
                if err.is::<WeakeningRefused>() {
                    ApiError(StatusCode::FORBIDDEN, err.to_string())
                } else {
                    ApiError::internal(err)
                }
            })
    })
    .await?;
    st.notify();
    Ok(Json(out))
}

#[derive(Deserialize)]
struct OpenFilter {
    open: Option<bool>,
}

async fn issues_list(
    State(st): State<AppState>,
    Path(repo): Path<String>,
    Query(q): Query<OpenFilter>,
) -> ApiJson<Vec<Issue>> {
    ok_json(st.service.list_issues(&repo, q.open.unwrap_or(true)))
}

async fn issue_get(State(st): State<AppState>, Path((repo, n)): Path<(String, u64)>) -> ApiJson<Issue> {
    ok_json(st.service.get_issue(&repo, n))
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
    Json(b): Json<IssueCreateBody>,
) -> ApiJson<Issue> {
    let actor = b.actor.as_deref().unwrap_or("http");
    notify_json(&st, st.service.create_issue(&repo, &b.title, &b.body, &b.labels, actor))
}

#[derive(Deserialize)]
struct HistoryImportBody {
    #[serde(default)]
    issues: Vec<ImportIssue>,
    #[serde(default)]
    prs: Vec<ImportPr>,
    #[serde(default)]
    skip_existing: bool,
    actor: Option<String>,
}

async fn history_import(
    State(st): State<AppState>,
    Path(repo): Path<String>,
    Json(b): Json<HistoryImportBody>,
) -> ApiJson<ImportSummary> {
    let actor = actor_or_http(b.actor);
    let req = ImportRequest {
        issues: b.issues,
        prs: b.prs,
        skip_existing: b.skip_existing,
    };
    blocking_notify(&st, move |svc| svc.import_history(&repo, req, &actor)).await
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
    Path((repo, n)): Path<(String, u64)>,
    Json(b): Json<IssueUpdateBody>,
) -> ApiJson<Issue> {
    let actor = b.actor.as_deref().unwrap_or("http");
    notify_json(
        &st,
        st.service.update_issue(
            &repo,
            n,
            b.title.as_deref(),
            b.body.as_deref(),
            b.state.as_deref(),
            b.labels.as_deref(),
            actor,
        ),
    )
}

async fn comments_list(State(st): State<AppState>, Path((repo, n)): Path<(String, u64)>) -> ApiJson<Vec<IssueComment>> {
    ok_json(st.service.list_comments(&repo, n))
}

#[derive(Deserialize)]
struct CommentBody {
    author: Option<String>,
    body: String,
}

async fn comment_create(
    State(st): State<AppState>,
    Path((repo, n)): Path<(String, u64)>,
    Json(b): Json<CommentBody>,
) -> ApiJson<IssueComment> {
    notify_json(
        &st,
        st.service
            .add_comment(&repo, n, b.author.as_deref().unwrap_or("http"), &b.body),
    )
}

async fn pr_comments_list(
    State(st): State<AppState>,
    Path((repo, n)): Path<(String, u64)>,
) -> ApiJson<Vec<IssueComment>> {
    require_pr(&st, &repo, n)?;
    ok_internal(st.service.list_pr_comments(&repo, n))
}

#[derive(Deserialize)]
struct PrCommentBody {
    author: Option<String>,
    body: String,
    file_path: Option<String>,
    line: Option<u64>,
    side: Option<String>,
}

async fn pr_comment_create(
    State(st): State<AppState>,
    Path((repo, n)): Path<(String, u64)>,
    Json(b): Json<PrCommentBody>,
) -> ApiJson<IssueComment> {
    require_pr(&st, &repo, n)?;
    let anchor =
        AnvilService::line_anchor(b.file_path.as_deref(), b.line, b.side.as_deref()).map_err(ApiError::bad_request)?;
    notify_json(
        &st,
        st.service.add_pr_comment(
            &repo,
            n,
            b.author.as_deref().unwrap_or("http"),
            &b.body,
            anchor.as_ref(),
        ),
    )
}

async fn prs_list(
    State(st): State<AppState>,
    Path(repo): Path<String>,
    Query(q): Query<OpenFilter>,
) -> ApiJson<Vec<PullRequest>> {
    ok_json(st.service.list_prs(&repo, q.open.unwrap_or(true)))
}

async fn prs_failing(State(st): State<AppState>) -> ApiJson<Vec<FailingPr>> {
    let failing = blocking(&st, |svc| {
        svc.failing_prs().map_err(|err| ApiError::internal(format!("{err:#}")))
    })
    .await?;
    Ok(Json(failing))
}

async fn pr_get(State(st): State<AppState>, Path((repo, n)): Path<(String, u64)>) -> ApiJson<PullRequest> {
    ok_json(st.service.get_pr(&repo, n))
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
    Json(b): Json<PrCreateBody>,
) -> ApiJson<PullRequest> {
    let actor = actor_or_http(b.actor);
    blocking_notify(&st, move |svc| {
        svc.create_pr(
            &repo,
            b.issue,
            &b.head_branch,
            &b.base_branch,
            &b.title,
            &b.body,
            b.draft,
            &actor,
        )
    })
    .await
}

#[derive(Deserialize)]
struct PrUpdateBody {
    title: Option<String>,
    body: Option<String>,
    draft: Option<bool>,
    state: Option<String>,
    actor: Option<String>,
}

async fn pr_update(
    State(st): State<AppState>,
    Path((repo, n)): Path<(String, u64)>,
    Json(b): Json<PrUpdateBody>,
) -> ApiJson<PullRequest> {
    AnvilService::validate_pr_update(b.title.as_deref(), b.body.as_deref(), b.draft, b.state.as_deref())
        .map_err(ApiError::bad_request)?;
    require_pr(&st, &repo, n)?;
    let actor = actor_or_http(b.actor);
    blocking_notify(&st, move |svc| {
        svc.update_pr(
            &repo,
            n,
            b.title.as_deref(),
            b.body.as_deref(),
            b.draft,
            b.state.as_deref(),
            &actor,
        )
    })
    .await
}

async fn pr_diff(State(st): State<AppState>, Path((repo, n)): Path<(String, u64)>) -> ApiJson<Value> {
    let diff = blocking(&st, move |svc| svc.pr_diff(&repo, n).map_err(|err| pr_error(&err))).await?;
    Ok(Json(json!({ "diff": diff })))
}

#[derive(Deserialize)]
struct PrMergeBody {
    #[serde(default)]
    allow_main: bool,
    actor: Option<String>,
}

async fn pr_merge(
    State(st): State<AppState>,
    Path((repo, n)): Path<(String, u64)>,
    Json(b): Json<PrMergeBody>,
) -> ApiJson<PullRequest> {
    let actor = actor_or_http(b.actor);
    blocking_notify(&st, move |svc| svc.merge_pr(&repo, n, b.allow_main, &actor)).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReviewedMergeBody {
    expected_head: String,
    actor: Option<String>,
}

async fn pr_merge_reviewed(
    State(st): State<AppState>,
    Path((repo, n)): Path<(String, u64)>,
    Json(b): Json<ReviewedMergeBody>,
) -> Result<Response, ApiError> {
    let actor = actor_or_http(b.actor);
    let result = blocking(&st, move |svc| {
        Ok(svc.merge_reviewed(&repo, n, &b.expected_head, &actor))
    })
    .await?;
    match result {
        Ok(pr) => {
            st.notify();
            Ok(Json(pr).into_response())
        }
        Err(err) if err.is::<anvil_core::git::MergeConflict>() => Ok((
            StatusCode::CONFLICT,
            Json(json!({"code": "merge_conflict", "error": format!("{err:#}")})),
        )
            .into_response()),
        Err(err) => Err(pr_error(&err)),
    }
}

async fn checks_list(State(st): State<AppState>, Path((repo, sha)): Path<(String, String)>) -> ApiJson<Vec<CheckRun>> {
    blocking(&st, move |svc| ok_json(svc.list_checks(&repo, &sha))).await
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
    Json(b): Json<CheckSetBody>,
) -> ApiJson<CheckRun> {
    let actor = actor_or_http(b.actor);
    blocking_notify(&st, move |svc| {
        svc.set_check(&repo, &sha, &b.name, &b.state, &b.summary, &actor)
    })
    .await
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

async fn mirror_push(
    State(st): State<AppState>,
    Path(repo): Path<String>,
    Json(b): Json<MirrorBody>,
) -> ApiJson<Value> {
    let actor = actor_or_http(b.actor);
    blocking_notify(&st, move |svc| {
        Ok(json!({ "sha": svc.mirror_push(&repo, &b.remote_url, &b.branch, b.leak_check, &actor)? }))
    })
    .await
}

async fn webhooks_list(State(st): State<AppState>) -> ApiJson<Vec<WebhookSub>> {
    ok_internal(st.service.list_webhooks())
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

async fn webhook_add(State(st): State<AppState>, Json(b): Json<WebhookBody>) -> ApiJson<WebhookSub> {
    ok_json(st.service.add_webhook(&b.url, b.repo.as_deref(), &b.events, &b.secret))
}

async fn webhook_remove(State(st): State<AppState>, Path(id): Path<i64>) -> ApiJson<Value> {
    Ok(Json(
        json!({ "removed": st.service.remove_webhook(id).map_err(ApiError::internal)? }),
    ))
}

#[derive(Deserialize)]
struct EventsQuery {
    repo: Option<String>,
    limit: Option<usize>,
}

async fn events_list(State(st): State<AppState>, Query(q): Query<EventsQuery>) -> ApiJson<Vec<ForgeEvent>> {
    ok_internal(st.service.recent_events(q.repo.as_deref(), q.limit.unwrap_or(60)))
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
