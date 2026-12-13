//! Project-scoped work items and the server-owned claim ledger (ADR-0032).
//!
//! The tracker provider owns work-item content; this surface owns the
//! project registry and the atomic claim mutex. A claim is unique per
//! `(project, item)` and per run while it is non-terminal.
//!
//! The concern split (arch gate 108, denkhaus/work#1937): the doors live
//! in the four concern modules — [`projects`], [`claims`], [`items`],
//! [`radius`] — and the cross-concern support (caller/project
//! resolution, tracker error mapping, the API converters) lives here.
//! `work_items.rs` stays the thin module baron: re-exports and router
//! wiring only.

mod claims;
mod items;
mod projects;
mod radius;

use std::sync::Arc;

use axum::http::StatusCode;
pub(super) use claims::{
    claim_next, get_gate_verdict, grant_claim, list_claim_events, list_claims, release_claim,
    retrieve_claim, transition_claim,
};
use fabro_api::types::WorkItem as ApiWorkItem;
use fabro_types::RunId;
use fabro_work::{TrackerProvider, WorkClaim, WorkItem, WorkProject};
pub(super) use items::{
    block_work_item, close_work_item, create_work_item, get_work_item, get_work_item_runs,
    lane_work_item, list_work_item_edges, list_work_items, lock_work_item, priority_work_item,
    refresh_work_item_view, relane_work_item, retrieve_work_item, unblock_work_item, unlock_work_item,
    update_work_item,
};
pub(super) use projects::{delete_project, list_projects, retrieve_project, upsert_project};
pub(super) use radius::{
    create_work_item_comment, get_work_item_radius, link_observation, list_work_item_comments,
    unlink_observation,
};

use crate::error::ApiError;
use crate::principal_middleware::{
    AuthContextSlot, RequiredRunManagementActor, request_worker_scopes,
};
use crate::server::AppState;

fn not_found(resource: &str, id: &str) -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, format!("{resource} not found: {id}"))
}

fn store_error(error: fabro_work::Error) -> ApiError {
    match error {
        fabro_work::Error::WorkProjectNotFound(id) => not_found("work project", &id),
        fabro_work::Error::WorkClaimNotFound(id) => not_found("work claim", &id),
        fabro_work::Error::InvalidClaimTransition { from, to } => ApiError::new(
            StatusCode::CONFLICT,
            format!("invalid work claim transition: {from} -> {to}"),
        ),
        fabro_work::Error::WorkClaimConflict(message) => {
            ApiError::new(StatusCode::CONFLICT, message)
        }
        fabro_work::Error::WorkProjectHasLiveClaims { project_id, count } => ApiError::with_code(
            StatusCode::CONFLICT,
            format!(
                "work project {project_id} holds {count} live claim(s) and cannot be deleted \
                 — release them first (`fabro work release --project {project_id} <item>`); the \
                 live ledger: `fabro work claims --project {project_id}`"
            ),
            "work_project_has_live_claims",
        ),
        fabro_work::Error::WorkItemLocked(item_key) => ApiError::with_code(
            StatusCode::CONFLICT,
            format!(
                "item {item_key} carries an operator lock — claiming is refused until an \
                 operator lifts it (`fabro work unlock {item_key}`)"
            ),
            "item_locked",
        ),
        other => {
            tracing::error!(error = %other, "work store operation failed");
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "work store operation failed",
            )
        }
    }
}

/// The link surface is a USER operation: a worker principal is refused
/// before any store call (the lane-move posture, denkhaus/work#1065).
/// Note (operator decision 2026-12-12, work#2154): the posture's lane
/// arm gained ONE narrow run exception — the `relane_work_item` door —
/// the link surface keeps the full refusal.
fn refuse_worker(auth: &RequiredRunManagementActor, action: &str) -> Result<(), ApiError> {
    if let fabro_types::Principal::Worker { run_id } = &auth.0 {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            format!("observation links are a user operation — run {run_id} may not {action}"),
        ));
    }
    Ok(())
}

pub(crate) async fn load_project(
    state: &Arc<AppState>,
    project_id: &str,
) -> Result<WorkProject, ApiError> {
    state
        .work_store()
        .project(project_id)
        .await
        .map_err(store_error)?
        .ok_or_else(|| not_found("work project", project_id))
}

/// `self` resolves to the project bound to the authenticated run's target
/// repository (project-agnostic workflows, ADR-0032 phase 3): the prompts
/// name neither vendor, repository nor project id — the run-scoped caller
/// says `self` and the server owns the binding. A non-run caller (a user)
/// has no `self`; every literal id takes the direct path.
async fn resolve_project(
    state: &Arc<AppState>,
    principal: &fabro_types::Principal,
    project_id: &str,
) -> Result<WorkProject, ApiError> {
    if project_id != "self" {
        return load_project(state, project_id).await;
    }
    let fabro_types::Principal::Worker { run_id } = principal else {
        return Err(ApiError::bad_request(
            "project `self` resolves through a run-scoped caller; a user names the project id",
        ));
    };
    run_own_project(state, run_id).await
}

/// The run→project seam behind `self`: a run's target repository names
/// the one work project its worker may touch (denkhaus/work#991).
async fn run_own_project(state: &Arc<AppState>, run_id: &RunId) -> Result<WorkProject, ApiError> {
    run_own_project_if_any(state, run_id).await?.ok_or_else(|| {
        ApiError::new(
            StatusCode::NOT_FOUND,
            format!("run {run_id} not found — cannot resolve its work project"),
        )
    })
}

/// [`run_own_project`] for a caller that may be runless: `None` when no
/// run answers the id (a runless supervisor token's throwaway run id,
/// ADR-0046) instead of the not-found refusal.
async fn run_own_project_if_any(
    state: &Arc<AppState>,
    run_id: &RunId,
) -> Result<Option<WorkProject>, ApiError> {
    let Ok(projection) = state.load_run_projection(run_id).await else {
        return Ok(None);
    };
    let Some(fabro_types::RunTarget::Git(target)) = projection.spec.target.as_ref() else {
        return Err(ApiError::bad_request(
            "run has no git target — its work project cannot resolve; name the project id",
        ));
    };
    state
        .work_store()
        .project_for_target(&target.repo)
        .await
        .map_err(store_error)?
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::NOT_FOUND,
                format!(
                    "no work project is bound to target repository {} — configure the project's \
                     targetRepo or name the project id",
                    target.repo
                ),
            )
        })
        .map(Some)
}

/// The work-route caller with its resolved project binding
/// (denkhaus/work#991, grill 2026-10-26): a user may name any project
/// and touch any claim (the human surface); the run's worker is BOUND
/// to the project its run's target repository names — reads and writes
/// alike (ADR-0019 least privilege), one policy for both delivery
/// forms: the agent run tools travel these routes with the same
/// principal, so hardening here binds them in the same breath.
#[derive(Debug)]
enum WorkCaller {
    /// A user: any project, any claim.
    User { project: WorkProject },
    /// The run's worker: the run's own project only.
    RunWorker {
        run_id:  RunId,
        project: WorkProject,
    },
}

impl WorkCaller {
    fn project(&self) -> &WorkProject {
        match self {
            Self::User { project } | Self::RunWorker { project, .. } => project,
        }
    }
}

/// Resolves the path's project id into a [`WorkCaller`]: users take the
/// direct (or `self`-refusing) path; workers resolve their own project
/// and every OTHER literal id — foreign reads included — is refused
/// with the run's scope in the message.
async fn resolve_caller_project(
    state: &Arc<AppState>,
    auth: &RequiredRunManagementActor,
    auth_slot: &AuthContextSlot,
    project_id: &str,
) -> Result<WorkCaller, ApiError> {
    resolve_caller_project_for_principal(state, &auth.0, auth_slot, project_id).await
}

/// The same caller/project resolution keyed on the raw principal, so a
/// supervisor-actor extractor (the comment write door, denkhaus/work#1753)
/// shares the runless-supervisor `self` handling with every management
/// door: the supervisor's explicit project id is authoritative.
async fn resolve_caller_project_for_principal(
    state: &Arc<AppState>,
    principal: &fabro_types::Principal,
    auth_slot: &AuthContextSlot,
    project_id: &str,
) -> Result<WorkCaller, ApiError> {
    match principal {
        fabro_types::Principal::User(_) => Ok(WorkCaller::User {
            project: resolve_project(state, principal, project_id).await?,
        }),
        fabro_types::Principal::Worker { run_id } => {
            let own = run_own_project_if_any(state, run_id).await?;
            // A runless supervisor (ADR-0046) has no run to anchor `self`
            // on: its explicit project id is authoritative, exactly as an
            // explicit run selector is for its run tools. Only the
            // supervisor capability earns this — a plain worker token
            // whose run is gone stays refused (denkhaus/work#1709).
            if own.is_none()
                && project_id != "self"
                && request_worker_scopes(auth_slot).has_supervisor()
            {
                return Ok(WorkCaller::RunWorker {
                    run_id:  *run_id,
                    project: load_project(state, project_id).await?,
                });
            }
            let Some(project) = own else {
                return Err(ApiError::bad_request(format!(
                    "project `self` needs the caller's run, and run {run_id} names no run — a \
                     runless session passes the project id explicitly (the work project's \
                     id, e.g. `fabro`)"
                )));
            };
            if project_id == "self" || project_id == project.project_id {
                Ok(WorkCaller::RunWorker {
                    run_id: *run_id,
                    project,
                })
            } else {
                Err(ApiError::new(
                    StatusCode::FORBIDDEN,
                    format!(
                        "run {run_id} is scoped to work project {} — {project_id} is beyond its \
                         scope",
                        project.project_id
                    ),
                ))
            }
        }
        // The management-actor extractors pass only users and scoped
        // workers; the supervisor actor is one of those two arms.
        _ => Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "work routes serve users and run workers only",
        )),
    }
}

/// One policy for claim-owning routes: a user may touch any claim; the
/// run's worker only claims whose `run_id` is its own (denkhaus/work#991).
fn bind_claim_to_caller(
    auth: &RequiredRunManagementActor,
    claim: &WorkClaim,
) -> Result<(), ApiError> {
    if let fabro_types::Principal::Worker { run_id } = &auth.0 {
        if claim.run_id != *run_id {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                // Kind-only (work#1043 finding 4): the refusal names
                // the condition — no run ids, no claim ids — so a
                // sibling run learns nothing enumerable about who holds
                // the claim (error-handling strategy: curated public
                // messages).
                "this claim is held by another run; a run may only touch its own claims"
                    .to_string(),
            ));
        }
    }
    Ok(())
}

/// `grant`/`next` are pinned to the authenticated run for workers
/// (denkhaus/work#991): a body runId naming a foreign run is refused
/// loudly instead of silently stamped — a caller bug must surface, not
/// land as a grant to the wrong run. Users keep granting for any run.
fn bind_granted_run_id(caller: &WorkCaller, request_run_id: RunId) -> Result<RunId, ApiError> {
    match caller {
        WorkCaller::User { .. } => Ok(request_run_id),
        WorkCaller::RunWorker { run_id, .. } => {
            if request_run_id == *run_id {
                Ok(request_run_id)
            } else {
                Err(ApiError::new(
                    StatusCode::FORBIDDEN,
                    format!(
                        "grant is pinned to the authenticated run {run_id} — body runId \
                         {request_run_id} names a different run",
                    ),
                ))
            }
        }
    }
}

/// Close and update are claim-bound for workers (denkhaus/work#991): the
/// run must HOLD a live claim on the item — closing or editing an item
/// another run works, or one nobody holds, is beyond the run's scope.
async fn require_claim_held_by_run(
    state: &Arc<AppState>,
    caller: &WorkCaller,
    item_key: &str,
) -> Result<(), ApiError> {
    let WorkCaller::RunWorker { run_id, project } = caller else {
        return Ok(());
    };
    let held = state
        .work_store()
        .active_claim_for_item(&project.project_id, item_key)
        .await
        .map_err(store_error)?;
    match held {
        Some(claim) if claim.run_id == *run_id => Ok(()),
        Some(claim) => Err(ApiError::new(
            StatusCode::FORBIDDEN,
            format!(
                "item {item_key} is claimed by run {} — run {run_id} may only close or edit its \
                 own claimed items",
                claim.run_id
            ),
        )),
        None => Err(ApiError::new(
            StatusCode::FORBIDDEN,
            format!(
                "item {item_key} has no live claim — run {run_id} may only close or edit items \
                 it holds a claim on",
            ),
        )),
    }
}

async fn tracker_for(
    state: &Arc<AppState>,
    project: &WorkProject,
) -> Result<Arc<dyn TrackerProvider>, ApiError> {
    state
        .work_tracker_for_project(project)
        .await
        .map_err(|error| {
            tracing::warn!(
                error = ?error,
                project_id = %project.project_id,
                "tracker provider is not available"
            );
            ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "tracker provider is not available",
            )
        })
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "map_err hands over ownership; a by-value error keeps call sites closure-free"
)]
fn tracker_failed(error: anyhow::Error) -> ApiError {
    // The typed classification first (denkhaus/work#1556): the port's
    // classified failures answer structured, machine-readable errors —
    // the quota class with the announced window in its meta — and only
    // unclassified failures fall to the prose chain.
    if let Some(classified) = error.downcast_ref::<fabro_work::TrackerError>() {
        tracker_classified(classified, &error)
    } else {
        tracing::warn!(error = ?error, "tracker provider failed (unclassified)");
        ApiError::new(StatusCode::BAD_GATEWAY, "tracker provider failed")
    }
}

/// The classified-tracker-failure answer (denkhaus/work#1556): each
/// class maps to its honest status and machine-readable code; the
/// quota class carries the announced window in its meta so callers can
/// wait precisely instead of guessing a sleep. The full internal chain
/// goes to the log (structured field), never into the API JSON — the
/// responses stay curated (the error-handling strategy, "Public vs
/// internal surfaces").
fn tracker_classified(classified: &fabro_work::TrackerError, chain: &anyhow::Error) -> ApiError {
    match classified {
        fabro_work::TrackerError::RateLimited { window } => {
            let mut meta = serde_json::Map::new();
            meta.insert(
                "window_seconds".to_string(),
                window.map_or(serde_json::Value::Null, |window| {
                    serde_json::Value::from(window.as_secs())
                }),
            );
            ApiError::with_code_and_meta(
                StatusCode::TOO_MANY_REQUESTS,
                rate_limited_detail(*window),
                "tracker_rate_limited",
                meta,
            )
        }
        fabro_work::TrackerError::NotFound => {
            tracing::debug!(error = ?chain, "tracker work item not found");
            ApiError::with_code(
                StatusCode::NOT_FOUND,
                "the tracker knows no such work item",
                "tracker_not_found",
            )
        }
        fabro_work::TrackerError::Conflict => {
            tracing::warn!(error = ?chain, "tracker refused the write as conflicting");
            ApiError::with_code(
                StatusCode::CONFLICT,
                "the tracker refused the write as conflicting",
                "tracker_conflict",
            )
        }
        fabro_work::TrackerError::Unavailable { retryable } => {
            tracing::warn!(error = ?chain, retryable = retryable, "tracker provider unavailable");
            let mut meta = serde_json::Map::new();
            meta.insert("retryable".to_string(), serde_json::Value::from(*retryable));
            ApiError::with_code_and_meta(
                StatusCode::SERVICE_UNAVAILABLE,
                "tracker provider unavailable",
                "tracker_unavailable",
                meta,
            )
        }
        other => {
            tracing::warn!(error = ?chain, class = %other, "tracker provider failed (unclassified class)");
            ApiError::new(StatusCode::BAD_GATEWAY, "tracker provider failed")
        }
    }
}

/// The quota class's detail (denkhaus/work#1556). With an announced
/// window the detail names the reset instant in the exact prose the
/// existing run-park fold parses (`… will reset at <RFC3339>` through
/// `fabro_llm::gateway::reset_window`): a gear lap whose stage records
/// this failure parks resumable (`Blocked { QuotaRateLimit }`) with its
/// work preserved instead of hard-failing — the park decision itself
/// rides the EXISTING quota-park machinery, this door only reports.
/// Without a window the door stays honest about not knowing.
fn rate_limited_detail(window: Option<std::time::Duration>) -> String {
    match window {
        Some(window) if window > std::time::Duration::ZERO => format!(
            "tracker quota exhausted; the window will reset at {}",
            (chrono::Utc::now() + window).to_rfc3339()
        ),
        Some(_) => {
            "tracker quota exhausted; the reset instant has passed — the next attempt may succeed"
                .to_string()
        }
        None => "tracker quota exhausted; the forge announced no reset window".to_string(),
    }
}

fn api_item(item: WorkItem) -> ApiWorkItem {
    ApiWorkItem {
        body:       item.body,
        item_key:   item.item_key,
        labels:     item.labels,
        // The lock badge (denkhaus/work#1420) is a store overlay, not
        // tracker state: unset here, stamped by the served-item read
        // path (served_items) or by the write doors' own truthful stamp.
        locked:     None,
        priority:   item.priority,
        state:      item.state,
        title:      item.title,
        updated_at: item.updated_at,
        url:        item.url,
        created_at: item.created_at,
        closed_at:  item.closed_at,
        // The dependency-edge overlay (work#1682) is store state, not
        // tracker content: unset here, stamped by the served-item read
        // path beside the lock badge.
        blocked_by: Vec::new(),
        blocks:     Vec::new(),
        // The age line (denkhaus/work#1589) is a read-path overlay like
        // the two above: unset here, stamped by the served-item read
        // path from the materialized view rows. Write doors answer
        // without it — they make no freshness claim.
        fetched_at: None,
    }
}
