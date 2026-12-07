use std::sync::Arc;
use std::sync::LazyLock;
use std::time::Duration;

use axum::extract::{Path, Query};
use axum::http::{HeaderValue, header};
use fabro_api::types::{
    MergeRepositoryPullRequestRequest, MergeRepositoryPullRequestResponse, PullRequestListResponse,
    RepositoryPullRequest,
};
use fabro_github::pull_request_forge::GitHubPullRequestForge;
use fabro_store::platform_records::{
    PlatformRecord, PullRequestLinkedRecord, PullRequestRequestedRecord,
};
use fabro_types::settings::run::MergeStrategy;
use fabro_work::{
    ForgeMergeMethod, ForgePullRequestError, PullRequestForge, TrackerProvider, WorkItem,
    WorkProject,
};
use regex::Regex;

use super::super::{
    ApiError, AppState, CloseRunPullRequestResponse, CreateRunPullRequestRequest, IntoResponse,
    Json, LinkRunPullRequestRequest, MergeRunPullRequestRequest, MergeRunPullRequestResponse,
    PullRequestLink, RequireRunScoped, Response, Router, RunId, State, StatusCode, get, info, post,
    run_records, warn,
};
use crate::principal_middleware::RequiredRunManagementActor;

pub(super) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/pull-requests", get(list_repository_pull_requests))
        .route(
            "/pull-requests/{number}/merge",
            post(merge_repository_pull_request),
        )
        .route(
            "/pull-requests/{number}/resolution",
            post(super::super::resolution_push::push_pull_request_resolution),
        )
        .route(
            "/runs/{id}/pull_request",
            get(get_run_pull_request)
                .post(create_run_pull_request)
                .put(link_run_pull_request)
                .delete(unlink_run_pull_request),
        )
        .route(
            "/runs/{id}/pull_request/merge",
            post(merge_run_pull_request),
        )
        .route(
            "/runs/{id}/pull_request/creation",
            get(get_run_pull_request_creation),
        )
        .route(
            "/runs/{id}/pull_request/close",
            post(close_run_pull_request),
        )
}

/// Advertised via the 202 `Retry-After` header; the Rust client's poll
/// interval (`PULL_REQUEST_CREATION_POLL_INTERVAL` in `fabro-client`) matches
/// this value.
const PULL_REQUEST_CREATION_RETRY_AFTER: Duration = Duration::from_secs(1);

#[expect(
    clippy::disallowed_types,
    reason = "Pull-request API validates public github.com URLs; these raw URLs are not credential-bearing log output."
)]
fn parse_github_owner_repo_from_url(url: &str, kind: &str) -> Result<(String, String), ApiError> {
    let parsed = fabro_http::Url::parse(url)
        .map_err(|err| ApiError::bad_request(format!("Invalid {kind}: {err}")))?;
    match parsed.host_str() {
        Some("github.com") => {}
        Some(host) => {
            return Err(ApiError::with_code(
                StatusCode::BAD_REQUEST,
                format!("Pull request operations support github.com only (got {host})."),
                "unsupported_host",
            ));
        }
        None => {
            return Err(ApiError::bad_request(format!(
                "Invalid {kind}: missing host"
            )));
        }
    }

    fabro_github::parse_github_owner_repo(url).map_err(|err| ApiError::bad_request(err.to_string()))
}

fn pull_request_record_from_link_request(
    body: &LinkRunPullRequestRequest,
) -> Result<PullRequestLink, ApiError> {
    PullRequestLink::from_github_url(body.html_url.trim()).map_err(|err| {
        let code = if err.contains("GitHub pull request URL") {
            "unsupported_pull_request_provider"
        } else {
            "invalid_pull_request_url"
        };
        ApiError::with_code(StatusCode::BAD_REQUEST, err, code)
    })
}

pub(in crate::server) async fn load_server_github_credentials(
    state: &AppState,
) -> Result<fabro_github::GitHubCredentials, ApiError> {
    let settings = state.server_settings();
    match state
        .github_credentials(&settings.server.integrations.github)
        .await
    {
        Ok(Some(creds)) => Ok(creds),
        Ok(None) => {
            warn!("GitHub integration unavailable on server: credentials not configured");
            Err(ApiError::with_code(
                StatusCode::SERVICE_UNAVAILABLE,
                "GitHub integration unavailable on server.",
                "integration_unavailable",
            ))
        }
        Err(err) => {
            warn!(error = %err, "GitHub integration unavailable on server");
            Err(ApiError::with_code(
                StatusCode::SERVICE_UNAVAILABLE,
                "GitHub integration unavailable on server.",
                "integration_unavailable",
            ))
        }
    }
}

pub(in crate::server) fn server_github_context<'a>(
    state: &'a AppState,
    creds: &'a fabro_github::GitHubCredentials,
) -> Result<fabro_github::GitHubContext<'a>, ApiError> {
    let http_client = state.http_client().map_err(|err| {
        ApiError::with_code(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("GitHub integration unavailable on server: {err}"),
            "integration_unavailable",
        )
    })?;
    Ok(fabro_github::GitHubContext::with_http_client(
        creds,
        state.github_api_base_url.as_str(),
        http_client,
    ))
}

fn github_pull_request_not_found_error(number: u64) -> ApiError {
    ApiError::with_code(
        StatusCode::BAD_GATEWAY,
        format!("Pull request #{number} was deleted on GitHub."),
        "github_not_found",
    )
}

fn pull_request_exists_error(record: &PullRequestLink) -> ApiError {
    ApiError::with_code(
        StatusCode::CONFLICT,
        format!("Pull request already exists at {}", record.html_url()),
        "pull_request_exists",
    )
}

pub(super) struct PullRequestGithubContext {
    pub(super) record: PullRequestLink,
    pub(super) owner:  String,
    pub(super) repo:   String,
    pub(super) number: u64,
    pub(super) creds:  fabro_github::GitHubCredentials,
}

async fn load_pull_request_record(
    state: &Arc<AppState>,
    id: &RunId,
) -> Result<PullRequestLink, ApiError> {
    let projection = state.load_run_projection(id).await?;
    projection.pull_request.clone().ok_or_else(|| {
        ApiError::with_code(
            StatusCode::NOT_FOUND,
            format!("No pull request found in store. Create one first with: fabro pr create {id}"),
            "no_stored_record",
        )
    })
}

fn github_coordinates_for_record(record: &PullRequestLink) -> (String, String, u64) {
    (record.owner.clone(), record.repo.clone(), record.number)
}

pub(super) async fn load_pull_request_github_context(
    state: &Arc<AppState>,
    id: &RunId,
) -> Result<PullRequestGithubContext, ApiError> {
    let record = load_pull_request_record(state, id).await?;
    let (owner, repo, number) = github_coordinates_for_record(&record);
    let creds = load_server_github_credentials(state.as_ref()).await?;
    Ok(PullRequestGithubContext {
        record,
        owner,
        repo,
        number,
        creds,
    })
}

/// Whether every file the patch touches is a run journal (`.fabro/journal/
/// *.jsonl`) — the run's own bookkeeping and nothing else (fabro-6ac5).
/// A patch naming no file at all is not journal-only.
fn patch_touches_only_the_run_journal(patch: &str) -> bool {
    let mut any_file = false;
    for line in patch.lines() {
        if let Some(path) = line.strip_prefix("+++ b/") {
            let path = path.split_whitespace().next().unwrap_or_default();
            if path.is_empty() {
                continue;
            }
            any_file = true;
            let is_journal = path.strip_prefix(".fabro/journal/").is_some_and(|rest| {
                rest.rsplit_once('.').is_some_and(|(_, ext)| {
                    ext.eq_ignore_ascii_case("jsonl") && rest.len() > "jsonl".len()
                })
            });
            if !is_journal {
                return false;
            }
        }
    }
    any_file
}

pub(in crate::server) struct RunPrInputs<'a> {
    pub(in crate::server) goal:              &'a str,
    pub(in crate::server) base_branch:       &'a str,
    pub(in crate::server) run_branch:        &'a str,
    pub(in crate::server) final_git_sha:     &'a str,
    pub(in crate::server) diff:              &'a str,
    pub(in crate::server) conclusion:        &'a fabro_types::Conclusion,
    pub(in crate::server) normalized_origin: String,
}

impl<'a> RunPrInputs<'a> {
    pub(in crate::server) fn extract(
        run_state: &'a fabro_store::RunProjection,
        force: bool,
    ) -> Result<Self, ApiError> {
        if let Some(record) = run_state.pull_request.as_ref() {
            return Err(pull_request_exists_error(record));
        }
        // The RUN's terminal status governs pull request creation (user
        // decision A, 2026-10-11): a failed run must not open one even
        // when a boundary conclusion remains under the failure (a
        // quota-park SoftStop rewrites the run to Failed; observed: run
        // 01M4KMWYRQDJ54ZSS08NJNH74N — PR #391 opened auto-merge-enabled
        // 6s after the failed exit, for work that never reached
        // tester/reviewer). The pushed run branch stays as the salvage
        // instrument; `force` is the deliberate salvage-PR path. The
        // CONCLUSION check further down guards the outcome record.
        if !force && !matches!(run_state.status, fabro_types::RunStatus::Succeeded { .. }) {
            return Err(ApiError::with_code(
                StatusCode::BAD_REQUEST,
                format!(
                    "Run status is '{}', expected succeeded — pull requests are created only \
                     for success-terminated runs (force to override)",
                    run_state.status
                ),
                "run_not_successful",
            ));
        }
        let run_spec = &run_state.spec;
        let origin_url = run_spec.repo_origin_url().ok_or_else(|| {
            ApiError::with_code(
                StatusCode::BAD_REQUEST,
                "Run has no repo origin URL — pull request creation requires git metadata.",
                "missing_repo_origin",
            )
        })?;
        let base_branch = run_spec.base_branch().ok_or_else(|| {
            ApiError::with_code(
                StatusCode::BAD_REQUEST,
                "Run has no base branch — pull request creation requires git metadata.",
                "missing_base_branch",
            )
        })?;
        let run_branch = run_state
            .start
            .as_ref()
            .and_then(|start| start.run_branch.as_deref())
            .ok_or_else(|| {
                ApiError::with_code(
                    StatusCode::BAD_REQUEST,
                    "Run has no run_branch — was it run with git push enabled?",
                    "missing_run_branch",
                )
            })?;
        let diff = run_state
            .conclusion
            .as_ref()
            .and_then(|conclusion| conclusion.diff.patch.as_deref())
            .filter(|d| !d.trim().is_empty())
            .ok_or_else(|| {
                ApiError::with_code(
                    StatusCode::BAD_REQUEST,
                    "Stored diff is empty — nothing to create a PR for",
                    "empty_diff",
                )
            })?;
        // Fork seam (fabro-6ac5, part b): a run whose ONLY change is its
        // own stage journal is bookkeeping, not work — a PR for it fakes
        // in-flight state on the line and briefly blocks the push gate
        // (observed: run 01M43QEE554G, a rate-limited revisor pass whose
        // one-line journal diff opened and auto-merged PR #386). Refuse
        // with a teaching error; `force` overrides.
        if !force && patch_touches_only_the_run_journal(diff) {
            return Err(ApiError::with_code(
                StatusCode::BAD_REQUEST,
                "The run's only change is its own stage journal — nothing to review or merge. \
                 Pull request creation is skipped for bookkeeping-only runs (force to override).",
                "bookkeeping_only_run",
            ));
        }
        let conclusion = run_state.conclusion.as_ref().ok_or_else(|| {
            ApiError::with_code(
                StatusCode::BAD_REQUEST,
                "Run is not finished yet.",
                "run_not_finished",
            )
        })?;
        let final_git_sha = conclusion
            .final_git_commit_sha
            .as_deref()
            .filter(|sha| !sha.trim().is_empty())
            .ok_or_else(|| {
                ApiError::with_code(
                    StatusCode::BAD_REQUEST,
                    "Run has no final git commit SHA — the remote branch cannot be verified.",
                    "missing_final_git_commit",
                )
            })?;
        if !force && !conclusion.status.is_successful() {
            return Err(ApiError::with_code(
                StatusCode::BAD_REQUEST,
                format!(
                    "Run's conclusion outcome is '{}', expected succeeded or partially_succeeded",
                    conclusion.status
                ),
                "conclusion_not_successful",
            ));
        }

        let normalized_origin = fabro_github::normalize_repo_origin_url(origin_url);
        parse_github_owner_repo_from_url(&normalized_origin, "repo origin URL")?;
        Ok(Self {
            goal: run_spec.graph.goal(),
            base_branch,
            run_branch,
            final_git_sha,
            diff,
            conclusion,
            normalized_origin,
        })
    }
}

fn unavailable_pull_request_response(
    record: PullRequestLink,
    reason: fabro_types::PullRequestDetailsUnavailableReason,
) -> fabro_types::PullRequestResponse {
    fabro_types::PullRequestResponse {
        data: fabro_types::PullRequest {
            link:    record,
            details: None,
        },
        meta: fabro_types::PullRequestMeta {
            details_status:             fabro_types::PullRequestDetailsStatus::Unavailable,
            details_unavailable_reason: Some(reason),
        },
    }
}

fn available_pull_request_response(
    record: PullRequestLink,
    details: fabro_types::PullRequestDetails,
) -> fabro_types::PullRequestResponse {
    fabro_types::PullRequestResponse {
        data: fabro_types::PullRequest {
            link:    record,
            details: Some(details),
        },
        meta: fabro_types::PullRequestMeta {
            details_status:             fabro_types::PullRequestDetailsStatus::Available,
            details_unavailable_reason: None,
        },
    }
}

#[derive(serde::Deserialize)]
struct ListPullRequestsQuery {
    #[serde(default = "default_state")]
    state: String,
    label: Option<String>,
    /// The repository to list (`owner/name`). Required — the server has
    /// no canonical repo of its own; the caller (the merger arm) reads
    /// it from its checkout's origin.
    repo:  String,
}

fn default_state() -> String {
    "open".to_string()
}

/// The forge pull-request port resolved from the server's integration:
/// today the GitHub adapter behind [`PullRequestForge`] — a
/// second forge slots in beside it without touching this handler or the
/// merger workflow that reads the door through the CLI.
pub(in crate::server) async fn label_door_forge(
    state: &AppState,
) -> Result<std::sync::Arc<dyn fabro_work::PullRequestForge>, Response> {
    let creds = load_server_github_credentials(state)
        .await
        .map_err(IntoResponse::into_response)?;
    let http_client = state.http_client().map_err(|err| {
        ApiError::with_code(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("GitHub integration unavailable on server: {err}"),
            "integration_unavailable",
        )
        .into_response()
    })?;
    Ok(std::sync::Arc::new(GitHubPullRequestForge::new(
        creds,
        state.github_api_base_url.clone(),
        http_client,
    )))
}

/// The label door (ADR-0040's session half, work#1205): repo-level pull
/// request listing through the server's forge integration. The merger's
/// label arm reads its session-PR worklist here — run-linked pull
/// requests carry no label and stay owned by the run verdict flow.
async fn list_repository_pull_requests(
    _auth: RequiredRunManagementActor,
    State(state): State<Arc<AppState>>,
    Query(query): Query<ListPullRequestsQuery>,
) -> Response {
    if !matches!(query.state.as_str(), "open" | "closed" | "all") {
        return ApiError::bad_request(format!(
            "unknown state '{}' (open | closed | all)",
            query.state
        ))
        .into_response();
    }
    let forge = match label_door_forge(state.as_ref()).await {
        Ok(forge) => forge,
        Err(err) => return err,
    };
    match forge
        .list_pull_requests(&query.repo, &query.state, query.label.as_deref())
        .await
    {
        Ok(listing) => Json(PullRequestListResponse {
            data: listing
                .into_iter()
                .map(|item| RepositoryPullRequest {
                    id:          item.id,
                    title:       item.title,
                    state:       item.state,
                    url:         item.url,
                    labels:      item.labels,
                    head_branch: item.head_branch,
                })
                .collect(),
        })
        .into_response(),
        Err(ForgePullRequestError::Conflict(detail) | ForgePullRequestError::Failed(detail)) => {
            warn!(error = %detail, "The label door listing failed");
            ApiError::new(StatusCode::BAD_GATEWAY, detail).into_response()
        }
        Err(fabro_work::ForgePullRequestError::NotFound) => ApiError::with_code(
            StatusCode::BAD_REQUEST,
            "The label door listing cannot name one pull request.".to_string(),
            "not_found",
        )
        .into_response(),
    }
}

/// The goal convention's key shape (denkhaus/work#1957): the same parse
/// the targeted-build goal uses — `Work <owner>/work#<n>`, full
/// provider-stable keys only. Convention-scoped on purpose: only this
/// spelling closes, never a guessed link, and a bare `work#<n>` (no
/// owner) is not the goal convention and closes nothing.
static GOAL_NAMED_ITEM_KEY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\bWork (?<key>[A-Za-z0-9_.\-]+/work#[0-9]+)")
        .expect("the goal-convention key regex compiles")
});

/// The goal-convention item keys a session pull-request body names, in
/// first-mention order without duplicates.
fn goal_named_item_keys(body: &str) -> Vec<String> {
    let mut keys = Vec::new();
    for key in GOAL_NAMED_ITEM_KEY
        .captures_iter(body)
        .map(|captures| captures["key"].to_string())
    {
        if !keys.contains(&key) {
            keys.push(key);
        }
    }
    keys
}

/// Close the goal-named items of one merged session pull request
/// (denkhaus/work#1957). Returns the keys that landed. Every skip is
/// loud (a `warn!` naming the pull request and the reason) and never a
/// failed merge: the close already has its landing, and the next lap's
/// idempotent re-merge retries anything this pass could not close.
async fn close_goal_named_session_items(
    state: &Arc<AppState>,
    auth: &RequiredRunManagementActor,
    forge: &dyn PullRequestForge,
    repo: &str,
    id: &str,
) -> Vec<String> {
    // The declared door (ADR-0052): a worker's workflow must declare
    // `work_item_close` — the merger workflow does, a plain worker does
    // not. The user principal is the human surface and always passes.
    if let fabro_types::Principal::Worker { run_id } = &auth.0 {
        match super::orchestration::grants_for_writer(state, run_id).await {
            Ok(grants) if !grants.work_item_close => {
                warn!(
                    pull_request = %id,
                    repo = %repo,
                    writer_run_id = %run_id,
                    "session close skipped: the writer's workflow declares no work_item_close \
                     grant (denkhaus/work#1957)"
                );
                return Vec::new();
            }
            Ok(_) => {}
            Err(error) => {
                warn!(
                    pull_request = %id,
                    error = ?error,
                    "session close skipped: the writer run's grants could not be read"
                );
                return Vec::new();
            }
        }
    }
    let body = match forge.pull_request_detail(repo, id).await {
        Ok(detail) => detail.body,
        Err(error) => {
            warn!(
                pull_request = %id,
                error = %error,
                "session close skipped: the merged pull request's body could not be read"
            );
            return Vec::new();
        }
    };
    let Some(body) = body else {
        warn!(
            pull_request = %id,
            "session close skipped: the merged pull request carries no body (unparseable)"
        );
        return Vec::new();
    };
    let keys = goal_named_item_keys(&body);
    if keys.is_empty() {
        warn!(
            pull_request = %id,
            "session close skipped: the body names no goal-convention item (Work <owner>/work#n)"
        );
        return Vec::new();
    }
    // The project whose target repository the session work integrated
    // into (the run-target resolution precedent): its tracker owns the
    // goal-named keys.
    let project = match state.work_store().project_for_target(repo).await {
        Ok(Some(project)) => project,
        Ok(None) => {
            warn!(
                pull_request = %id,
                repo = %repo,
                "session close skipped: no work project targets this repository"
            );
            return Vec::new();
        }
        Err(error) => {
            warn!(
                pull_request = %id,
                error = ?error,
                "session close skipped: the work project read failed"
            );
            return Vec::new();
        }
    };
    let tracker = match super::work::tracker_for(state, &project).await {
        Ok(tracker) => tracker,
        Err(error) => {
            warn!(
                pull_request = %id,
                error = ?error,
                "session close skipped: the tracker provider is unavailable"
            );
            return Vec::new();
        }
    };
    let reason = format!(
        "session pull request #{id} merged into {repo} — goal-named close at the merge \
         (denkhaus/work#1957)"
    );
    let mut closed = Vec::new();
    for key in keys {
        // Convention-scoped, never guessed: the key's repository must be
        // the project's own tracker repository.
        let key_repo = key.split('#').next().unwrap_or_default();
        if key_repo != project.tracker_repo {
            warn!(
                pull_request = %id,
                item_key = %key,
                tracker_repo = %project.tracker_repo,
                "session close skipped: the goal-named key lives outside this project's tracker"
            );
            continue;
        }
        let Some(item) = load_tracker_item(tracker.as_ref(), &project, &key).await else {
            continue;
        };
        if item.state != "open" {
            info!(
                pull_request = %id,
                item_key = %key,
                state = %item.state,
                "session close skipped: the goal-named item is already closed"
            );
            continue;
        }
        if let Err(skip) = session_close_radius_open(state, &project, &key, id).await {
            warn!(pull_request = %id, item_key = %key, reason = %skip, "session close skipped");
            continue;
        }
        if let Err(error) = tracker.close(&project, &key, &reason).await {
            warn!(
                pull_request = %id,
                item_key = %key,
                error = %error,
                "session close skipped: the tracker close failed"
            );
            continue;
        }
        release_session_claim(state, &project, &key, id).await;
        info!(
            pull_request = %id,
            item_key = %key,
            "session close landed: the goal-named item closed at the merge"
        );
        closed.push(key);
    }
    closed
}

/// Load one tracker item for the session close arm: `None` is a loud
/// skip (not found or the tracker read failed), never a guess.
async fn load_tracker_item(
    tracker: &dyn TrackerProvider,
    project: &WorkProject,
    key: &str,
) -> Option<WorkItem> {
    match tracker.get(project, key).await {
        Ok(item) => item,
        Err(error) => {
            warn!(
                item_key = %key,
                error = %error,
                "session close skipped: the tracker read failed"
            );
            None
        }
    }
}

/// The radius gate (ADR-0038) for the session close: `Err(reason)`
/// names why the close must wait (an open blocking radius — the
/// tracker's own deferral state, the next lap retries after it clears).
async fn session_close_radius_open(
    state: &Arc<AppState>,
    project: &WorkProject,
    key: &str,
    id: &str,
) -> Result<(), String> {
    match super::work::closure_radius(state, project, key).await {
        Ok(radius) if radius.blocking.is_empty() => Ok(()),
        Ok(radius) => Err(format!(
            "the closure radius holds {} open item(s) the close must wait for (pull request \
             #{id})",
            radius.blocking.len()
        )),
        Err(error) => Err(format!("the closure radius read failed: {error}")),
    }
}

/// Release a live claim the close leaves behind (the close verb's own
/// user-path semantics): the tracker item is closed, so a live claim on
/// it is healed by release, best effort — a failed projection enqueues
/// the outbox job.
async fn release_session_claim(
    state: &Arc<AppState>,
    project: &WorkProject,
    key: &str,
    id: &str,
) {
    let claim = match state
        .work_store()
        .active_claim_for_item(&project.project_id, key)
        .await
    {
        Ok(claim) => claim,
        Err(error) => {
            warn!(
                pull_request = %id,
                item_key = %key,
                error = ?error,
                "session close: reading the live claim failed (the close stands)"
            );
            return;
        }
    };
    let Some(claim) = claim else { return };
    if let Err(error) = state.work_store().release(&claim.claim_id, "item closed").await {
        warn!(
            pull_request = %id,
            item_key = %key,
            error = ?error,
            "session close: releasing the live claim failed (the close stands, the reconciler \
             heals it)"
        );
    }
    super::work::best_effort_clear_claim(state, project, &claim).await;
}

/// The label door's write side (work#1205): merge one repository pull
/// request by its id — the session half of ADR-0040. The
/// run-scoped merge door above stays the authority for run-linked pull
/// requests.
///
/// The goal-named session close (denkhaus/work#1957): a session pull
/// request whose body names work items through the goal convention
/// (`Work <owner>/work#<n>`, the same parse the targeted-build goal
/// uses) closes those items at the merge — the run-arm's mark+close
/// chain never reaches session landings, so the items would rot open in
/// the develop lane. The parse is convention-scoped: only goal-
/// convention spellings close, never guessed links, and a body without
/// one (or a worker whose workflow declares no `work_item_close` grant,
/// ADR-0052) skips LOUDLY. Close-arm failures never fail the landed
/// merge: the next lap's idempotent re-merge retries the close
/// (gap-safe, the merger sweep's own posture).
async fn merge_repository_pull_request(
    auth: RequiredRunManagementActor,
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<MergeRepositoryPullRequestRequest>,
) -> Response {
    if id.is_empty() {
        return ApiError::bad_request("id must not be empty".to_string()).into_response();
    }
    let forge = match label_door_forge(state.as_ref()).await {
        Ok(forge) => forge,
        Err(err) => return err,
    };
    let method = match body.method {
        MergeStrategy::Merge => ForgeMergeMethod::Merge,
        MergeStrategy::Squash => ForgeMergeMethod::Squash,
        MergeStrategy::Rebase => ForgeMergeMethod::Rebase,
    };
    match forge.merge_pull_request(&body.repo, &id, method).await {
        Ok(()) => {
            let closed_items = close_goal_named_session_items(
                &state,
                &auth,
                forge.as_ref(),
                &body.repo,
                &id,
            )
            .await;
            let url = forge
                .list_pull_requests(&body.repo, "all", None)
                .await
                .ok()
                .and_then(|listing| {
                    listing
                        .into_iter()
                        .find(|item| item.id == id)
                        .map(|item| item.url)
                })
                .unwrap_or_default();
            Json(MergeRepositoryPullRequestResponse {
                id,
                url,
                method: body.method,
                closed_items,
            })
            .into_response()
        }
        Err(fabro_work::ForgePullRequestError::NotFound) => ApiError::with_code(
            StatusCode::NOT_FOUND,
            format!("No pull request '{id}' in {}", body.repo),
            "not_found",
        )
        .into_response(),
        // The typed conflict signal (denkhaus/work#1869): the same
        // merge_conflict code the run merge door carries — the label
        // arm routes the session pull request to the resolve pass as a
        // packet on exactly this code, never on prose.
        Err(fabro_work::ForgePullRequestError::Conflict(detail)) => ApiError::with_code(
            StatusCode::CONFLICT,
            format!("The pull request cannot merge: {detail}"),
            "merge_conflict",
        )
        .into_response(),
        Err(fabro_work::ForgePullRequestError::Failed(detail)) => {
            warn!(error = %detail, "The label door merge failed");
            ApiError::new(StatusCode::BAD_GATEWAY, detail).into_response()
        }
    }
}

async fn create_run_pull_request(
    RequireRunScoped(id): RequireRunScoped,
    State(state): State<Arc<AppState>>,
    Json(body): Json<CreateRunPullRequestRequest>,
) -> Response {
    let run_state = match state.load_run_projection(&id).await {
        Ok(run_state) => run_state,
        Err(err) => return err.into_response(),
    };
    // Answer before taking the per-run create lock: a running worker holds
    // that lock for the whole creation, and an already-pending request only
    // needs its current status.
    if let Some(creation) = run_state
        .pull_request_creation
        .as_ref()
        .filter(|creation| creation.is_pending())
    {
        return accepted_pull_request_creation_response(&id, creation.clone());
    }
    if let Err(err) = RunPrInputs::extract(&run_state, body.force) {
        return err.into_response();
    }
    if let Err(err) = load_server_github_credentials(state.as_ref()).await {
        return err.into_response();
    }
    let model = if let Some(model) = body.model {
        model
    } else if let Some(configured) = run_state
        .spec
        .settings
        .run
        .pull_request
        .as_ref()
        .and_then(|settings| settings.model.clone())
    {
        // Fork (fabro-890b): an explicit `[run.pull_request] model` wins
        // over the catalog default; a per-request body model wins over both.
        configured
    } else {
        let catalog = state.catalog();
        let configured = state.ready_llm_provider_ids().await;
        match catalog.default_offering_for(&configured) {
            Some(entry) => entry.model.id().to_string(),
            None => {
                return ApiError::bad_request("no LLM model is available for PR generation")
                    .into_response();
            }
        }
    };
    let _create_guard = state.pull_request_creation_work.locks().lock(id).await;
    let creation_id = fabro_types::PullRequestCreationId::new();
    // Under the create lock, the projection is the latest word on whether a
    // pull request exists or a creation is already pending.
    let run_state = match state.load_run_projection(&id).await {
        Ok(run_state) => run_state,
        Err(err) => return err.into_response(),
    };
    let appended = run_state.pull_request.is_none()
        && !run_state
            .pull_request_creation
            .as_ref()
            .is_some_and(fabro_types::PullRequestCreation::is_pending);
    if appended {
        let record = PlatformRecord::PullRequestRequested(PullRequestRequestedRecord {
            creation_id,
            model,
            force: body.force,
        });
        if let Err(err) = run_records::append(&state, id, record).await {
            return ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, err.to_string())
                .into_response();
        }
    }

    let run_state = match state.load_run_projection(&id).await {
        Ok(run_state) => run_state,
        Err(err) => return err.into_response(),
    };
    if !appended {
        if let Some(creation) = run_state
            .pull_request_creation
            .as_ref()
            .filter(|creation| creation.is_pending())
        {
            return accepted_pull_request_creation_response(&id, creation.clone());
        }
        if let Some(record) = run_state.pull_request.as_ref() {
            return pull_request_exists_error(record).into_response();
        }
        return ApiError::new(
            StatusCode::CONFLICT,
            "Pull request creation state changed. Retry the request.",
        )
        .into_response();
    }

    let Some(creation) = run_state.pull_request_creation.clone() else {
        return ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Pull request creation was accepted but its status is unavailable.",
        )
        .into_response();
    };
    state.enqueue_pull_request_creation(id, creation.requested_at);
    state.notify_pull_request_scheduler();
    accepted_pull_request_creation_response(&id, creation)
}

fn accepted_pull_request_creation_response(
    run_id: &RunId,
    creation: fabro_types::PullRequestCreation,
) -> Response {
    let mut response = (StatusCode::ACCEPTED, Json(creation)).into_response();
    let location = format!("/api/v1/runs/{run_id}/pull_request/creation");
    response.headers_mut().insert(
        header::LOCATION,
        HeaderValue::try_from(location).expect("run ids are header-safe ASCII"),
    );
    response.headers_mut().insert(
        header::RETRY_AFTER,
        HeaderValue::from(PULL_REQUEST_CREATION_RETRY_AFTER.as_secs()),
    );
    response
}

async fn get_run_pull_request_creation(
    RequireRunScoped(id): RequireRunScoped,
    State(state): State<Arc<AppState>>,
) -> Response {
    let run_state = match state.load_run_projection(&id).await {
        Ok(run_state) => run_state,
        Err(err) => return err.into_response(),
    };
    match run_state.pull_request_creation.clone() {
        Some(creation) => Json(creation).into_response(),
        None => ApiError::with_code(
            StatusCode::NOT_FOUND,
            "No explicit pull request creation was requested for this run.",
            "no_pull_request_creation",
        )
        .into_response(),
    }
}

async fn link_run_pull_request(
    RequireRunScoped(id): RequireRunScoped,
    State(state): State<Arc<AppState>>,
    Json(body): Json<LinkRunPullRequestRequest>,
) -> Response {
    let _create_guard = state.pull_request_creation_work.locks().lock(id).await;
    let pull_request = match pull_request_record_from_link_request(&body) {
        Ok(record) => record,
        Err(err) => return err.into_response(),
    };
    if let Err(err) = state.load_run_projection(&id).await {
        return err.into_response();
    }
    let record =
        PlatformRecord::PullRequestLinked(PullRequestLinkedRecord::from_link(&pull_request));
    if let Err(err) = run_records::append(&state, id, record).await {
        return ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response();
    }

    Json(pull_request).into_response()
}

async fn unlink_run_pull_request(
    RequireRunScoped(id): RequireRunScoped,
    State(state): State<Arc<AppState>>,
) -> Response {
    let _create_guard = state.pull_request_creation_work.locks().lock(id).await;
    let run_state = match state.load_run_projection(&id).await {
        Ok(run_state) => run_state,
        Err(err) => return err.into_response(),
    };
    let Some(pull_request) = run_state.pull_request.clone() else {
        return ApiError::with_code(
            StatusCode::NOT_FOUND,
            format!("No pull request found in store. Create one first with: fabro pr create {id}"),
            "no_stored_record",
        )
        .into_response();
    };
    let record =
        PlatformRecord::PullRequestUnlinked(PullRequestLinkedRecord::from_link(&pull_request));
    if let Err(err) = run_records::append(&state, id, record).await {
        return ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response();
    }

    Json(pull_request).into_response()
}

async fn get_run_pull_request(
    RequireRunScoped(id): RequireRunScoped,
    State(state): State<Arc<AppState>>,
) -> Response {
    let record = match load_pull_request_record(&state, &id).await {
        Ok(record) => record,
        Err(err) => return err.into_response(),
    };
    let (owner, repo, number) = github_coordinates_for_record(&record);
    let creds = match load_server_github_credentials(state.as_ref()).await {
        Ok(creds) => creds,
        Err(err) => {
            warn!(error = ?err, "Returning stored pull request without live GitHub details");
            return Json(unavailable_pull_request_response(
                record,
                fabro_types::PullRequestDetailsUnavailableReason::IntegrationUnavailable,
            ))
            .into_response();
        }
    };
    let github = match server_github_context(state.as_ref(), &creds) {
        Ok(github) => github,
        Err(err) => {
            warn!(error = ?err, "Returning stored pull request without live GitHub details");
            return Json(unavailable_pull_request_response(
                record,
                fabro_types::PullRequestDetailsUnavailableReason::IntegrationUnavailable,
            ))
            .into_response();
        }
    };

    match fabro_github::get_pull_request(&github, &owner, &repo, number).await {
        Ok(github) => Json(available_pull_request_response(record, github.into())).into_response(),
        Err(fabro_github::PullRequestApiError::NotFound { .. }) => {
            warn!("Returning stored pull request because GitHub no longer has the PR");
            Json(unavailable_pull_request_response(
                record,
                fabro_types::PullRequestDetailsUnavailableReason::NotFound,
            ))
            .into_response()
        }
        Err(err) => {
            warn!(error = %err, "Returning stored pull request without live GitHub details");
            Json(unavailable_pull_request_response(
                record,
                fabro_types::PullRequestDetailsUnavailableReason::FetchFailed,
            ))
            .into_response()
        }
    }
}

async fn merge_run_pull_request(
    RequireRunScoped(id): RequireRunScoped,
    State(state): State<Arc<AppState>>,
    Json(body): Json<MergeRunPullRequestRequest>,
) -> Response {
    let ctx = match load_pull_request_github_context(&state, &id).await {
        Ok(ctx) => ctx,
        Err(err) => return err.into_response(),
    };
    let github = match server_github_context(state.as_ref(), &ctx.creds) {
        Ok(github) => github,
        Err(err) => return err.into_response(),
    };

    match fabro_github::merge_pull_request(&github, &ctx.owner, &ctx.repo, ctx.number, body.method)
        .await
    {
        // This door records no state itself: the merged-wait's observation
        // is the writer that settles the link — and carries the merge
        // commit's SHA (work#1933). The SHA from this merge response is
        // dropped here.
        Ok(_) => Json(MergeRunPullRequestResponse {
            number:   i64::try_from(ctx.number)
                .expect("stored pull request number should fit in i64"),
            html_url: ctx.record.html_url(),
            method:   body.method,
        })
        .into_response(),
        Err(fabro_github::PullRequestApiError::NotFound { .. }) => {
            github_pull_request_not_found_error(ctx.number).into_response()
        }
        Err(err) => ApiError::new(StatusCode::BAD_GATEWAY, err.to_string()).into_response(),
    }
}

async fn close_run_pull_request(
    RequireRunScoped(id): RequireRunScoped,
    State(state): State<Arc<AppState>>,
) -> Response {
    let ctx = match load_pull_request_github_context(&state, &id).await {
        Ok(ctx) => ctx,
        Err(err) => return err.into_response(),
    };
    let github = match server_github_context(state.as_ref(), &ctx.creds) {
        Ok(github) => github,
        Err(err) => return err.into_response(),
    };

    match fabro_github::close_pull_request(&github, &ctx.owner, &ctx.repo, ctx.number).await {
        Ok(()) => {
            // Record the closed outcome on the stored link
            // (denkhaus/work#1173): the projection folds it onto
            // `pull_request.state` for the run list and the board's PR
            // chip. Idempotent — an already-settled link is not
            // re-recorded — and a store failure still answers the close
            // (the close is a fact on GitHub either way).
            if ctx.record.state != Some(fabro_types::PullRequestState::Closed) {
                if let Err(err) =
                    run_records::append(&state, id, PlatformRecord::PullRequestClosed).await
                {
                    warn!(error = ?err, run_id = %id, pr_number = ctx.number,
                        "recording the closed pull request state failed");
                }
            }
            Json(CloseRunPullRequestResponse {
                number:   i64::try_from(ctx.number)
                    .expect("stored pull request number should fit in i64"),
                html_url: ctx.record.html_url(),
            })
            .into_response()
        }
        Err(fabro_github::PullRequestApiError::NotFound { .. }) => {
            github_pull_request_not_found_error(ctx.number).into_response()
        }
        Err(err) => ApiError::new(StatusCode::BAD_GATEWAY, err.to_string()).into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::patch_touches_only_the_run_journal;

    #[test]
    fn a_journal_only_patch_is_bookkeeping() {
        // the PR #386 shape (fabro-6ac5): a rate-limited run whose only
        // change is its own stage journal
        let patch = "\
diff --git a/.fabro/journal/01M43QEE554G.jsonl b/.fabro/journal/01M43QEE554G.jsonl
index 1111111..2222222 100644
--- a/.fabro/journal/01M43QEE554G.jsonl
+++ b/.fabro/journal/01M43QEE554G.jsonl
@@ -1,0 +2 @@
+{\"kind\":\"stage\"}
";
        assert!(patch_touches_only_the_run_journal(patch));
    }

    #[test]
    fn a_patch_with_real_work_is_not_bookkeeping() {
        let patch = "\
diff --git a/.fabro/journal/x.jsonl b/.fabro/journal/x.jsonl
--- a/.fabro/journal/x.jsonl
+++ b/.fabro/journal/x.jsonl
@@ -1,0 +2 @@
+x
diff --git a/lib/lib.rs b/lib/lib.rs
--- a/lib/lib.rs
+++ b/lib/lib.rs
@@ -1 +1 @@
-fn a() {}
+fn b() {}
";
        assert!(!patch_touches_only_the_run_journal(patch));
    }

    #[test]
    fn code_only_and_headerless_patches_are_not_bookkeeping() {
        let code_only = "\
diff --git a/lib/lib.rs b/lib/lib.rs
--- a/lib/lib.rs
+++ b/lib/lib.rs
@@ -1 +1 @@
-a
+b
";
        assert!(!patch_touches_only_the_run_journal(code_only));
        assert!(!patch_touches_only_the_run_journal("no headers at all"));
        assert!(!patch_touches_only_the_run_journal(""));
    }

    #[test]
    fn other_dot_fabro_files_do_not_count_as_the_journal() {
        let skills_only = "\
diff --git a/.fabro/skills/x.md b/.fabro/skills/x.md
--- a/.fabro/skills/x.md
+++ b/.fabro/skills/x.md
@@ -1 +1 @@
-a
+b
";
        assert!(!patch_touches_only_the_run_journal(skills_only));
    }
}
