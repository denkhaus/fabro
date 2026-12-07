//! Project-scoped work items and the server-owned claim ledger (ADR-0032).
//!
//! The tracker provider owns work-item content; this surface owns the
//! project registry and the atomic claim mutex. A claim is unique per
//! `(project, item)` and per run while it is non-terminal.

use std::collections::{BTreeMap, HashMap};
use std::str::FromStr as _;
use std::sync::Arc;

use axum_extra::extract::Query as ExtraQuery;
use chrono::Utc;
use fabro_api::types::{
    GateActiveRun, GateVerdictResponse, WorkClaim as ApiWorkClaim,
    WorkClaimEvent as ApiWorkClaimEvent, WorkClaimEventListResponse, WorkClaimGrantOutcome,
    WorkClaimGrantRequest, WorkClaimGrantResponse, WorkClaimListResponse, WorkClaimNextOutcome,
    WorkClaimNextRequest, WorkClaimNextResponse, WorkClaimReleaseRequest, WorkClaimState,
    WorkClaimTransitionRequest, WorkItem as ApiWorkItem, WorkItemCloseRequest,
    WorkItemCloseResponse, WorkItemCommentCreateRequest, WorkItemCommentList,
    WorkItemCreateRequest, WorkItemLaneRequest, WorkItemListResponse, WorkItemLockRequest,
    WorkItemRadiusResponse, WorkItemRefreshRequest, WorkItemRefreshResponse, WorkItemRunsList,
    WorkItemUpdateRequest, WorkObservationLinkOutcome, WorkObservationLinkRequest,
    WorkObservationLinkResponse, WorkObservationUnlinkResponse, WorkProject as ApiWorkProject,
    WorkProjectListResponse, WorkProjectUpsertRequest,
};
use fabro_store::platform_records::{
    PlatformRecord, PlatformRecordKind, WorkClaimedRecord, WorkLandedRecord, WorkReleasedRecord,
};
use fabro_store::{RunSummaryListQuery, RunSummaryVisibility};
use fabro_types::{RunId, SortDirection};
use fabro_work::{
    ClaimState, GrantOutcome, GrantRequest, TrackerProvider, WorkClaim, WorkClaimEvent, WorkItem,
    WorkItemDraft, WorkItemFilter, WorkItemSort, WorkItemStateFilter, WorkProject,
};

use super::super::{
    ApiError, AppState, IntoResponse, Json, Path, Response, Router, State, StatusCode, get, post,
    run_records, work_claim_pool,
};
use crate::principal_middleware::{
    AuthContextSlot, RequestAuth, RequiredRunManagementActor, RequiredSupervisorActor,
    RequiredUser, request_worker_scopes,
};

pub(super) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/projects", get(list_projects))
        .route(
            "/projects/{projectId}",
            get(retrieve_project)
                .put(upsert_project)
                .delete(delete_project),
        )
        .route(
            "/projects/{projectId}/claims",
            get(list_claims).post(grant_claim),
        )
        .route("/projects/{projectId}/gate-verdict", get(get_gate_verdict))
        .route(
            "/projects/{projectId}/work-items",
            get(list_work_items).post(create_work_item),
        )
        .route("/projects/{projectId}/work-items/item", get(get_work_item))
        .route(
            "/projects/{projectId}/work-items/runs",
            get(get_work_item_runs),
        )
        .route(
            "/projects/{projectId}/work-items/close",
            post(close_work_item),
        )
        .route(
            "/projects/{projectId}/work-items/link",
            post(link_observation),
        )
        .route(
            "/projects/{projectId}/work-items/{itemKey}/radius",
            get(get_work_item_radius),
        )
        .route(
            "/projects/{projectId}/work-items/{itemKey}/comments",
            get(list_work_item_comments).post(create_work_item_comment),
        )
        .route(
            "/projects/{projectId}/work-items/unlink",
            post(unlink_observation),
        )
        .route(
            "/projects/{projectId}/work-items/update",
            post(update_work_item),
        )
        .route(
            "/projects/{projectId}/work-items/lane",
            post(lane_work_item),
        )
        .route(
            "/projects/{projectId}/work-items/lock",
            post(lock_work_item),
        )
        .route(
            "/projects/{projectId}/work-items/unlock",
            post(unlock_work_item),
        )
        .route(
            "/projects/{projectId}/work-items/refresh",
            post(refresh_work_item_view),
        )
        .route("/projects/{projectId}/next", post(claim_next))
        .route("/projects/{projectId}/work-item", get(retrieve_work_item))
        .route("/claims/{claimId}", get(retrieve_claim))
        .route("/claims/{claimId}/transition", post(transition_claim))
        .route("/claims/{claimId}/release", post(release_claim))
        .route("/claims/{claimId}/events", get(list_claim_events))
}

async fn list_projects(
    _auth: RequiredUser,
    State(state): State<Arc<AppState>>,
) -> Result<Response, ApiError> {
    let projects = state.work_store().projects().await.map_err(store_error)?;
    let response = WorkProjectListResponse {
        data: projects.into_iter().map(api_project).collect(),
    };
    Ok(Json(response).into_response())
}

async fn retrieve_project(
    _auth: RequiredUser,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<String>,
) -> Result<Response, ApiError> {
    let project = state
        .work_store()
        .project(&project_id)
        .await
        .map_err(store_error)?
        .ok_or_else(|| not_found("work project", &project_id))?;
    Ok(Json(api_project(project)).into_response())
}

async fn upsert_project(
    _auth: RequiredUser,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<String>,
    Json(request): Json<WorkProjectUpsertRequest>,
) -> Result<Response, ApiError> {
    validate_project_id(&project_id)?;
    if project_id == "self" {
        return Err(ApiError::bad_request(
            "project id `self` is reserved for run-scoped project resolution",
        ));
    }
    validate_project(&request)?;
    let project = WorkProject {
        project_id:               project_id.clone(),
        display_name:             request.display_name,
        tracker_provider:         request.tracker_provider,
        tracker_repo:             request.tracker_repo,
        target_repo:              request.target_repo,
        project_label:            request.project_label,
        lane_labels:              request.lane_labels.into_iter().collect::<BTreeMap<_, _>>(),
        claim_label_prefix:       request
            .claim_label_prefix
            .unwrap_or_else(|| fabro_work::DEFAULT_CLAIM_LABEL_PREFIX.to_owned()),
        claim_comment_enabled:    request.claim_comment_enabled.unwrap_or(false),
        backpressure_open_pr_cap: request.backpressure_open_pr_cap.unwrap_or(0),
    };
    state
        .work_store()
        .upsert_project(&project)
        .await
        .map_err(store_error)?;
    Ok(Json(api_project(project)).into_response())
}

/// The project delete door (denkhaus/work#1832): an operator action —
/// the `RequiredUser` extractor refuses a worker principal before this
/// body runs, so no run tool reaches it and none exists (ADR-0019). The
/// store refuses, fail-closed, while the project holds a live claim; the
/// teaching refusal names the count and the release door. Otherwise the
/// store removes the record with everything scoped to it in one
/// transaction, and the observations whose links went with it re-derive
/// their materialized triage state once (the write doors' contract,
/// work#1385). The tracker repository is deliberately not touched:
/// archiving it stays an operator decision.
async fn delete_project(
    _auth: RequiredUser,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<String>,
) -> Result<Response, ApiError> {
    let deletion = state
        .work_store()
        .delete_project(&project_id)
        .await
        .map_err(store_error)?
        .ok_or_else(|| not_found("work project", &project_id))?;
    for (run_id, seq) in &deletion.links {
        super::observation_triage::rederive_and_materialize(&state, run_id, *seq).await;
    }
    tracing::info!(
        project_id = %project_id,
        claims = deletion.claims,
        links = deletion.links.len(),
        "work project deleted; the tracker repository is untouched (archiving it is an operator          decision)"
    );
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn list_claims(
    auth: RequiredRunManagementActor,
    RequestAuth(auth_slot): RequestAuth,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<String>,
) -> Result<Response, ApiError> {
    // Workers read their own project's ledger only (denkhaus/work#991).
    let caller = resolve_caller_project(&state, &auth, &auth_slot, &project_id).await?;
    let claims = state
        .work_store()
        .active_claims(&caller.project().project_id)
        .await
        .map_err(store_error)?;
    let response = WorkClaimListResponse {
        data: claims
            .into_iter()
            .map(api_claim)
            .collect::<Result<_, _>>()?,
    };
    Ok(Json(response).into_response())
}

/// How many run rows one gate-verdict page reads. The listing is paged
/// only to bound one request's memory; the verdict walks EVERY page —
/// the full listing is the door's input, never a sample.
const GATE_RUNS_PAGE_LIMIT: u32 = 500;

/// The claim-hold verdict door (denkhaus/work#1474): the push gate's
/// classification, computed server-side over the ledger. The run arm
/// walks the FULL run listing (visibility all — the door classifies
/// terminality itself through `fabro_work::gate_verdict`, never the
/// server's `is_active` scoping), minus the SHELF: archived runs are
/// shelved (work#1952 — the archive is the outcome shelf, not a flight
/// state), so the door drops them before classification; a claim on a
/// shelved run resolves to no row and rides to the reconciler, the
/// same territory as a claim on a deleted run. The claim arm reads the
/// project's live claims. The classification lives in `fabro-work`
/// beside the hold seam, so a waiting-family change lands there alone
/// and this door re-tests it. A claim on a parked `human_needed` run is
/// a deliberate hold, not work in flight (denkhaus/work#1591): it never
/// blocks the push, but the verdict names it in `parked` so the
/// operator can disposition it directly. Callers fail closed: an
/// unreachable door is a refused gate, never an open one.
async fn get_gate_verdict(
    auth: RequiredRunManagementActor,
    RequestAuth(auth_slot): RequestAuth,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<String>,
) -> Result<Response, ApiError> {
    let caller = resolve_caller_project(&state, &auth, &auth_slot, &project_id).await?;
    let project_id = caller.project().project_id.clone();
    let claims = state
        .work_store()
        .active_claims(&project_id)
        .await
        .map_err(store_error)?;
    let mut runs = Vec::new();
    let mut kinds = HashMap::new();
    let mut offset = 0;
    loop {
        let query = RunSummaryListQuery {
            visibility: RunSummaryVisibility::All,
            limit: GATE_RUNS_PAGE_LIMIT,
            offset,
            ..RunSummaryListQuery::default()
        };
        let page = state
            .stores
            .run_summaries
            .list(&query, Utc::now())
            .await
            .map_err(|err| {
                tracing::error!(
                    error = ?err,
                    project_id = %project_id,
                    "gate verdict run listing read failed"
                );
                ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Reading the run listing for the gate verdict failed.",
                )
            })?;
        for run in page.data {
            // The SHELF exclusion (work#1952, the loop's retro sprint
            // 108): an archived run is SHELVED — the archive is the
            // outcome shelf, not a flight state. The gate's
            // flight-check excludes it entirely: no active listing, and
            // a claim on a shelved run rides to the reconciler (the
            // same territory as a claim on a deleted run). Live
            // evidence: the 2026-12-05 deploy window — two archived
            // blocked parks kept the trunk gate closed while nothing
            // was in flight.
            if run.lifecycle.archived {
                continue;
            }
            kinds.insert(run.id, run.lifecycle.status.kind());
            runs.push((run.id, run.lifecycle.status));
        }
        if !page.has_more {
            break;
        }
        offset += GATE_RUNS_PAGE_LIMIT;
    }
    let verdict = fabro_work::gate_verdict(&runs, &claims);
    let response = GateVerdictResponse {
        open:     verdict.active.is_empty() && verdict.blocking.is_empty(),
        active:   verdict
            .active
            .iter()
            .map(|run_id| GateActiveRun {
                run_id:      run_id.to_string(),
                status_kind: kinds
                    .get(run_id)
                    .map_or_else(|| "unknown".to_string(), ToString::to_string),
            })
            .collect(),
        blocking: verdict
            .blocking
            .into_iter()
            .map(api_claim)
            .collect::<Result<_, _>>()?,
        // The deliberate holds (denkhaus/work#1591): claims on parked
        // needs-human runs never block, but the verdict names them so
        // the operator can disposition them directly.
        parked:   verdict
            .parked
            .into_iter()
            .map(api_claim)
            .collect::<Result<_, _>>()?,
    };
    Ok(Json(response).into_response())
}

async fn grant_claim(
    auth: RequiredRunManagementActor,
    RequestAuth(auth_slot): RequestAuth,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<String>,
    Json(request): Json<WorkClaimGrantRequest>,
) -> Result<Response, ApiError> {
    let run_id = request
        .run_id
        .parse::<RunId>()
        .map_err(|err| ApiError::bad_request(format!("invalid runId: {err}")))?;
    let caller = resolve_caller_project(&state, &auth, &auth_slot, &project_id).await?;
    // Workers grant into their own project for their OWN run only
    // (denkhaus/work#991): a foreign body runId is refused loudly.
    let run_id = bind_granted_run_id(&caller, run_id)?;
    let project = caller.project();
    let outcome = state
        .work_store()
        .grant(&GrantRequest {
            project_id: project.project_id.clone(),
            item_key: request.item_key.clone(),
            run_id,
            lane: request.lane,
        })
        .await
        .map_err(store_error)?;
    let (outcome, claim, item_key) = match outcome {
        GrantOutcome::Granted(claim) => {
            let key = claim.item_key.clone();
            (WorkClaimGrantOutcome::Granted, claim, key)
        }
        GrantOutcome::AlreadyHeld(claim) => {
            let key = claim.item_key.clone();
            (WorkClaimGrantOutcome::AlreadyHeld, claim, key)
        }
        GrantOutcome::Conflict(claim) => {
            let key = claim.item_key.clone();
            (WorkClaimGrantOutcome::Conflict, claim, key)
        }
    };
    // The granted item rides along (tool parity with /next: one call
    // returns claim + item; null when the tracker cannot serve it).
    let mut item = None;
    if matches!(
        outcome,
        WorkClaimGrantOutcome::Granted | WorkClaimGrantOutcome::AlreadyHeld
    ) {
        if let Ok(tracker) = tracker_for(&state, project).await {
            item = tracker.get(project, &item_key).await.ok().flatten();
        }
    }
    Ok(Json(WorkClaimGrantResponse {
        outcome,
        claim: api_claim(claim)?,
        item: item.map(api_item),
    })
    .into_response())
}

async fn retrieve_claim(
    auth: RequiredRunManagementActor,
    State(state): State<Arc<AppState>>,
    Path(claim_id): Path<String>,
) -> Result<Response, ApiError> {
    validate_claim_id(&claim_id)?;
    let claim = state
        .work_store()
        .claim(&claim_id)
        .await
        .map_err(store_error)?
        .ok_or_else(|| not_found("work claim", &claim_id))?;
    bind_claim_to_caller(&auth, &claim)?;
    Ok(Json(api_claim(claim)?).into_response())
}

async fn transition_claim(
    auth: RequiredRunManagementActor,
    State(state): State<Arc<AppState>>,
    Path(claim_id): Path<String>,
    Json(request): Json<WorkClaimTransitionRequest>,
) -> Result<Response, ApiError> {
    validate_claim_id(&claim_id)?;
    // The binding check runs BEFORE the store mutation: a foreign claim
    // is refused without side effects (denkhaus/work#991).
    load_bound_claim(&state, &auth, &claim_id).await?;
    let claim = state
        .work_store()
        .transition(
            &claim_id,
            store_state(request.state),
            request.reason.as_deref(),
            request.pr_url.as_deref(),
        )
        .await
        .map_err(store_error)?;
    if claim.state.holds_item() {
        if let Ok(Some(project)) = state.work_store().project(&claim.project_id).await {
            best_effort_clear_claim(&state, &project, &claim).await;
        }
    } else {
        append_work_record(
            &state,
            claim.run_id,
            PlatformRecord::WorkReleased(WorkReleasedRecord {
                claim_id:   claim.claim_id.clone(),
                project_id: claim.project_id.clone(),
                item_key:   claim.item_key.clone(),
                reason:     claim
                    .release_reason
                    .clone()
                    .unwrap_or_else(|| claim.state.as_str().to_string()),
            }),
        )
        .await;
    }
    Ok(Json(api_claim(claim)?).into_response())
}

async fn release_claim(
    auth: RequiredRunManagementActor,
    State(state): State<Arc<AppState>>,
    Path(claim_id): Path<String>,
    Json(request): Json<WorkClaimReleaseRequest>,
) -> Result<Response, ApiError> {
    validate_claim_id(&claim_id)?;
    // The binding check runs BEFORE the store mutation: a foreign claim
    // is refused without side effects (denkhaus/work#991).
    load_bound_claim(&state, &auth, &claim_id).await?;
    let claim = state
        .work_store()
        .release(&claim_id, &request.reason)
        .await
        .map_err(store_error)?;
    if let Ok(Some(project)) = state.work_store().project(&claim.project_id).await {
        best_effort_clear_claim(&state, &project, &claim).await;
    }
    append_work_record(
        &state,
        claim.run_id,
        PlatformRecord::WorkReleased(WorkReleasedRecord {
            claim_id:   claim.claim_id.clone(),
            project_id: claim.project_id.clone(),
            item_key:   claim.item_key.clone(),
            reason:     format!("released: {}", request.reason),
        }),
    )
    .await;
    Ok(Json(api_claim(claim)?).into_response())
}

async fn list_claim_events(
    auth: RequiredRunManagementActor,
    State(state): State<Arc<AppState>>,
    Path(claim_id): Path<String>,
) -> Result<Response, ApiError> {
    validate_claim_id(&claim_id)?;
    // Workers read their own claims' event streams only
    // (denkhaus/work#991).
    let claim = state
        .work_store()
        .claim(&claim_id)
        .await
        .map_err(store_error)?
        .ok_or_else(|| not_found("work claim", &claim_id))?;
    bind_claim_to_caller(&auth, &claim)?;
    let events = state
        .work_store()
        .events(&claim_id)
        .await
        .map_err(store_error)?;
    let response = WorkClaimEventListResponse {
        data: events.into_iter().map(api_event).collect(),
    };
    Ok(Json(response).into_response())
}

fn validate_project_id(project_id: &str) -> Result<(), ApiError> {
    let valid = !project_id.is_empty()
        && project_id.len() <= 63
        && project_id
            .chars()
            .next()
            .is_some_and(|first| first.is_ascii_lowercase() || first.is_ascii_digit())
        && project_id
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-');
    if valid {
        Ok(())
    } else {
        Err(ApiError::bad_request(
            "projectId must match ^[a-z0-9][a-z0-9-]{0,62}$",
        ))
    }
}

fn validate_claim_id(claim_id: &str) -> Result<(), ApiError> {
    uuid::Uuid::parse_str(claim_id)
        .map(|_| ())
        .map_err(|_| ApiError::bad_request("claimId must be a UUID"))
}

fn validate_project(request: &WorkProjectUpsertRequest) -> Result<(), ApiError> {
    for (field, value) in [
        ("displayName", &request.display_name),
        ("trackerProvider", &request.tracker_provider),
        ("trackerRepo", &request.tracker_repo),
        ("projectLabel", &request.project_label),
    ] {
        if value.trim().is_empty() {
            return Err(ApiError::bad_request(format!("{field} must not be empty")));
        }
    }
    if request
        .claim_label_prefix
        .as_deref()
        .is_some_and(|prefix| prefix.trim().is_empty())
    {
        return Err(ApiError::bad_request("claimLabelPrefix must not be empty"));
    }
    Ok(())
}

fn not_found(resource: &str, id: &str) -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, format!("{resource} not found: {id}"))
}

/// The stable code of the mandatory-filing-label refusal (work#2026,
/// operator decision 2026-12-07): a create through ANY door that lacks
/// one `prio:p0`-`prio:p4` label and one `type:<t>` label answers 422
/// with this code, and the detail names the missing families.
const FILING_MISSING_MANDATORY_LABELS_CODE: &str = "filing_missing_mandatory_labels";

/// The type-label vocabulary the mandate accepts (work#2026).
const MANDATORY_TYPE_VALUES: [&str; 4] = ["task", "bug", "feature", "epic"];

/// True when the label is one of `prio:p0`-`prio:p4` — exactly one
/// digit 0-4 after the family prefix, so `prio:p12` or `prio:px` does
/// not satisfy the mandate.
fn is_priority_label(label: &str) -> bool {
    match label.strip_prefix("prio:p") {
        Some(rest) => matches!(rest, "0" | "1" | "2" | "3" | "4"),
        None => false,
    }
}

/// True when the label is one of `type:task|bug|feature|epic`.
fn is_type_label(label: &str) -> bool {
    match label.strip_prefix("type:") {
        Some(rest) => MANDATORY_TYPE_VALUES.contains(&rest),
        None => false,
    }
}

/// The mandatory filing labels (work#2026): EVERY work-item create —
/// CLI, engine tool, any future door — carries one priority and one
/// type label among its labels. The check runs on the ASSEMBLED set
/// (project label + caller labels) before any tracker write, and the
/// 422 refusal names the missing families so a client fixes the labels
/// in one round.
fn validate_mandatory_filing_labels(labels: &[String]) -> Result<(), ApiError> {
    let mut missing: Vec<&'static str> = Vec::new();
    if !labels.iter().any(|label| is_priority_label(label)) {
        missing.push("prio");
    }
    if !labels.iter().any(|label| is_type_label(label)) {
        missing.push("type");
    }
    if missing.is_empty() {
        return Ok(());
    }
    Err(ApiError::with_code(
        StatusCode::UNPROCESSABLE_ENTITY,
        format!(
            "filing refused: a work-item create must carry one `prio:p0`-`prio:p4` priority \
             label and one `type:task|bug|feature|epic` type label (work#2026) — missing: {}",
            missing.join(", ")
        ),
        FILING_MISSING_MANDATORY_LABELS_CODE,
    ))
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

async fn list_work_items(
    auth: RequiredRunManagementActor,
    RequestAuth(auth_slot): RequestAuth,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<String>,
    ExtraQuery(params): ExtraQuery<WorkItemQuery>,
) -> Result<Response, ApiError> {
    // Workers list their own project's items only — foreign reads are
    // refused, not just foreign writes (denkhaus/work#991, ADR-0019).
    let caller = resolve_caller_project(&state, &auth, &auth_slot, &project_id).await?;
    let project = caller.project();
    let tracker = tracker_for(&state, project).await?;
    // Which states the listing enumerates (work#1476): the default stays
    // OPEN — every pre-#1476 caller's answer, unchanged; `all` is the
    // census read (the friction-score swap). Unknown values are refused
    // loudly, never silently narrowed.
    let state_filter = match params.state.as_deref() {
        None | Some("open") => WorkItemStateFilter::Open,
        Some("closed") => WorkItemStateFilter::Closed,
        Some("all") => WorkItemStateFilter::All,
        Some(other) => {
            return Err(ApiError::bad_request(format!(
                "unknown state '{other}' (open | closed | all)"
            )));
        }
    };
    // The cursor (work#1476) names the page to serve: the previous
    // response's `nextCursor` verbatim, the first page when absent. The
    // token is the 1-based page number — the same walk the tracker
    // provider serves, opaque to the client. It overrides an explicit
    // `page` so a walker can never double-read a page boundary.
    let page = match params.cursor.as_deref().map(str::trim) {
        None | Some("") => params.page.unwrap_or(1).max(1),
        Some(cursor) => match cursor.parse::<u32>() {
            Ok(n) if n >= 1 => n,
            _ => {
                return Err(ApiError::bad_request(
                    "invalid cursor — pass the previous response's nextCursor verbatim, \
                     or omit it for the first page",
                ));
            }
        },
    };
    let page_size = params.limit.unwrap_or(50).clamp(1, 100) as usize;
    // The sort (denkhaus/work#1853): the runs list's `sort` + `direction`
    // pair, plus the `-` prefix as the short form of `direction=desc`
    // (it wins over an explicit `asc`). The column names the filter the
    // materialized view sorts by — over the WHOLE project, before the
    // page is cut — so the door reads ONE page, whatever the sort. An
    // unknown column or direction is refused with the teaching list.
    let (sort, prefix_descending) = match params.sort.as_deref().map(str::trim) {
        None | Some("") => (None, false),
        Some(value) => match value.strip_prefix('-') {
            Some(column) => (Some(parse_sort_column(column)?), true),
            None => (Some(parse_sort_column(value)?), false),
        },
    };
    let direction = match params.direction.as_deref().map(str::trim) {
        None | Some("") => SortDirection::default(),
        Some(value) => match SortDirection::from_str(value) {
            Ok(direction) => direction,
            Err(_) => {
                return Err(ApiError::bad_request(format!(
                    "unknown direction '{}' (asc | desc)",
                    params.direction.as_deref().unwrap_or_default()
                )));
            }
        },
    };
    // The door's default direction is ASCENDING — the pre-#1853 meaning
    // of a bare `updated` or `priority` (oldest / lowest first); the
    // shared type defaults to `Desc` for the runs list.
    let direction = if prefix_descending {
        SortDirection::Desc
    } else if params.direction.as_deref().is_none_or(str::is_empty) {
        SortDirection::Asc
    } else {
        direction
    };
    // The pager's truthful total (denkhaus/work#1296): the tracker's
    // counting read names the number of items the filter matches,
    // independent of paging — the page-window estimate is gone. The
    // materialized view also names the age of the project's view.
    let page = usize::try_from(page).unwrap_or(1);
    let listing = tracker
        .list_with_total(project, WorkItemFilter {
            lane: params.lane,
            limit: page_size,
            query: params.query,
            label: params.label,
            priority: params.priority,
            page,
            state: state_filter,
            sort,
            direction,
        })
        .await
        .map_err(tracker_failed)?;
    let total = listing.total;
    let items = listing.items;
    // The served-item read path (work#1488): ONE overlay of the
    // operator-lock badge — the store read happens once for the page.
    let served = served_items(&state, project, items).await?;
    // The next-page cursor (work#1476), the full-page heuristic: a page
    // that filled its page size MAY have more (the caller walks until a
    // short page or a null cursor — the `gh --paginate` posture); a
    // short page is the last one, whatever the total said.
    let next_cursor = if served.len() == page_size {
        Some(page.saturating_add(1).to_string())
    } else {
        None
    };
    let response = WorkItemListResponse {
        data: served,
        total: total.map(|total| total.min(i64::MAX.unsigned_abs()).cast_signed()),
        next_cursor,
        // The freshness line: the oldest row of the project's view, or
        // null when the provider serves none.
        view_fetched_at: listing.view_fetched_at,
    };
    Ok(Json(response).into_response())
}

/// One sort column of the `sort` query parameter, or the refusal naming
/// every column the list sorts by.
fn parse_sort_column(value: &str) -> Result<WorkItemSort, ApiError> {
    WorkItemSort::from_str(value).map_err(|_| {
        ApiError::bad_request(format!(
            "unknown sort '{value}' ({})",
            WorkItemSort::teaching_list()
        ))
    })
}

#[derive(Debug, Default, serde::Deserialize)]
struct WorkItemQuery {
    lane:      Option<String>,
    limit:     Option<u32>,
    query:     Option<String>,
    /// Raw tracker label name, filtered beside the project/lane labels
    /// (denkhaus/work#1001).
    label:     Option<String>,
    /// Priority name (canonical values `p0`-`p3`), served as the
    /// `prio:<priority>` label beside the project/lane labels
    /// (denkhaus/work#1665).
    priority:  Option<String>,
    /// 1-based results page; `limit` is the page size (denkhaus/work#1001).
    page:      Option<u32>,
    /// Server-side sort column (denkhaus/work#1853): `filed`, `updated`,
    /// `priority`, `title`, `state` or `key`; a `-` prefix inverts.
    /// The tracker filter carries it — the materialized view sorts
    /// before paging. Unknown values are refused with the column list.
    sort:      Option<String>,
    /// Which way `sort` runs (the runs list's `direction`): `asc` or
    /// `desc`. Unset means `asc` here; a `-` prefix wins over it.
    direction: Option<String>,
    /// Which states the listing enumerates: `open` (the default),
    /// `closed`, or `all` — the census read (work#1476).
    state:     Option<String>,
    /// The previous response's opaque next-page token (work#1476);
    /// absent or empty starts at the first page. Overrides `page`.
    cursor:    Option<String>,
}

/// One work item by key, including closed items (denkhaus/work#1235):
/// the list's text `query` searches title and body, so a key-addressed
/// fetch needs its own door — the web work view's detail read. The key
/// rides a QUERY parameter: it is opaque (`owner/repo#n`), and a slash
/// inside a path parameter is not routable (the path form 400'd on the
/// encoded slash in the first live proof, 2026-11-10).
#[derive(Debug, serde::Deserialize)]
struct WorkItemGetQuery {
    /// camelCase on the wire (the spec's `itemKey`) — the first
    /// multi-word query param on this surface.
    #[serde(rename = "itemKey")]
    item_key: String,
}

async fn get_work_item(
    auth: RequiredRunManagementActor,
    RequestAuth(auth_slot): RequestAuth,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<String>,
    ExtraQuery(query): ExtraQuery<WorkItemGetQuery>,
) -> Result<Response, ApiError> {
    let caller = resolve_caller_project(&state, &auth, &auth_slot, &project_id).await?;
    let project = caller.project();
    let tracker = tracker_for(&state, project).await?;
    let item = tracker
        .get(project, &query.item_key)
        .await
        .map_err(tracker_failed)?
        .ok_or_else(|| ApiError::not_found(format!("work item `{}` not found", query.item_key)))?;
    Ok(Json(served_item(&state, project, item).await?).into_response())
}

/// The linked-runs read (denkhaus/work#1536): the runs that claimed the
/// item over the WHOLE claim history — released and superseded claims
/// included; the claim ledger is the item → runs edge, the same walk
/// the closure radius starts with (ADR-0038) — as canonical run
/// summaries, NEWEST FIRST by each run's creation time. A run whose
/// durable summary row is gone is skipped with a warn, never an error:
/// the summary row is the projection this door serves, and a missing
/// row must not wedge the read (the radius's degrade philosophy).
/// Same authorization and item-existence gate as the detail read.
async fn get_work_item_runs(
    auth: RequiredRunManagementActor,
    RequestAuth(auth_slot): RequestAuth,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<String>,
    ExtraQuery(query): ExtraQuery<WorkItemGetQuery>,
) -> Result<Response, ApiError> {
    let caller = resolve_caller_project(&state, &auth, &auth_slot, &project_id).await?;
    let project = caller.project();
    let tracker = tracker_for(&state, project).await?;
    tracker
        .get(project, &query.item_key)
        .await
        .map_err(tracker_failed)?
        .ok_or_else(|| ApiError::not_found(format!("work item `{}` not found", query.item_key)))?;
    let linked = state
        .work_store()
        .runs_for_item(&project.project_id, &query.item_key)
        .await
        .map_err(store_error)?;
    let now = Utc::now();
    let mut summaries = Vec::with_capacity(linked.len());
    for run_id in linked {
        match state.stores.run_summaries.get(&run_id, now).await {
            Ok(Some(summary)) => summaries.push(summary),
            Ok(None) => {
                tracing::warn!(
                    run_id = %run_id,
                    "linked run has no summary row; the runs read skips it"
                );
            }
            Err(error) => {
                tracing::warn!(
                    run_id = %run_id,
                    error = %error,
                    "linked run summary read failed; the runs read skips it"
                );
            }
        }
    }
    // Newest first: the newest run's badge leads the detail panel. The
    // creation time is the ULID's embedded instant, so two runs claimed
    // in the same millisecond tie — the run id is the deterministic
    // tie-break (a newer ULID sorts higher).
    summaries.sort_by(|left, right| {
        right
            .timestamps
            .created_at
            .cmp(&left.timestamps.created_at)
            .then_with(|| right.id.cmp(&left.id))
    });
    let runs = state.decorate_run_summaries(summaries).await;
    Ok(Json(WorkItemRunsList { runs }).into_response())
}

async fn create_work_item(
    auth: RequiredRunManagementActor,
    RequestAuth(auth_slot): RequestAuth,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<String>,
    Json(request): Json<WorkItemCreateRequest>,
) -> Result<Response, ApiError> {
    if request.title.trim().is_empty() {
        return Err(ApiError::bad_request("title must not be empty"));
    }
    if request.body.trim().is_empty() {
        return Err(ApiError::bad_request("body must not be empty"));
    }
    // The observation refs arrive as the canonical type (with_replacement)
    // — no parsing, only the u64→seq identity (ADR-0044: filing IS
    // linking; the links land beside the tracker create below).
    let observations = request.observations;
    let caller = resolve_caller_project(&state, &auth, &auth_slot, &project_id).await?;
    let project = caller.project();
    let tracker = tracker_for(&state, project).await?;
    let mut labels = vec![project.project_label.clone()];
    labels.extend(request.labels);
    labels.sort();
    labels.dedup();
    // The mandatory filing labels (work#2026): the assembled set must
    // carry both families — refused before any tracker write.
    validate_mandatory_filing_labels(&labels)?;
    let item = tracker
        .create(project, WorkItemDraft {
            title: request.title,
            body: request.body,
            labels,
        })
        .await
        .map_err(tracker_failed)?;
    // The link half (ADR-0044): the create door is the worker's only
    // link write — the rows land beside the tracker create, idempotently
    // (an already-linked pair stays one link; dedupe at the link). A
    // link failure fails the REQUEST (the item exists; the caller
    // retries with the same refs and the dedupe keeps the chain whole)
    // — never a silently unlinked filing, the break this door exists to
    // close. Each landed link is a write door of the triage read model
    // (work#1385): the referenced record's derived state re-derives
    // once and materializes beside the record.
    for reference in observations {
        state
            .work_store()
            .link_observation(
                &project.project_id,
                &item.item_key,
                &reference.run_id,
                reference.seq,
            )
            .await
            .map_err(|err| {
                tracing::error!(
                    error = ?err,
                    item_key = %item.item_key,
                    run_id = %reference.run_id,
                    seq = reference.seq,
                    "observation link write failed at create"
                );
                ApiError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!(
                        "The work item was created ({}), but linking its observation failed — \
                         retry the same create; the link dedupe keeps the chain whole.",
                        item.item_key
                    ),
                )
            })?;
        super::observation_triage::rederive_and_materialize(
            &state,
            &reference.run_id,
            reference.seq,
        )
        .await;
    }
    Ok((StatusCode::CREATED, Json(api_item(item))).into_response())
}

async fn close_work_item(
    auth: RequiredRunManagementActor,
    RequestAuth(auth_slot): RequestAuth,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<String>,
    Json(request): Json<WorkItemCloseRequest>,
) -> Result<Response, ApiError> {
    // A close without evidence is no close — refuse at the boundary for
    // every client (retro finding 2026-10-26), before any store or
    // tracker call.
    if request.reason.trim().is_empty() {
        return Err(ApiError::bad_request(
            "close reason must not be empty — a close carries its evidence",
        ));
    }
    let caller = resolve_caller_project(&state, &auth, &auth_slot, &project_id).await?;
    let project = caller.project();
    // Worker closes (ADR-0039 stage E): a run closes an item only when
    // its workflow declares the `work_item_close` grant (ADR-0052), and
    // only for an item whose claim's run carries `closable: enabled`.
    // The own-claim arm is retired — a run never closes its own item
    // (decision 1); the closing pass is the closer (decision 6). The
    // authorized close LANDS the claim
    // (merge-complete) instead of releasing it.
    let worker_close_claim =
        worker_close_authority(&state, &auth, project, &request.item_key).await?;
    // The closure-radius gate (ADR-0038), blocking half only (work#1434):
    // a claimed item whose BLOCKING radius is open — open work items
    // linked through non-painpoint observations of its runs — is
    // refused; `force` overrides, and the response lists what the
    // override rode over. Painpoint-born links are soft residuals: they
    // ride the response as the residual-pointer note, never the gate.
    // The gate covers BOTH delivery forms (agent run tools and user
    // CLI): it lives in the verb, not in a caller.
    let radius = closure_radius(&state, project, &request.item_key).await?;
    let forced = request.force.unwrap_or(false);
    if !radius.blocking.is_empty() && !forced {
        let listing = radius
            .blocking
            .iter()
            .map(|item| format!("{} ({})", item.item_key, item.title))
            .collect::<Vec<_>>()
            .join("; ");
        tracing::warn!(
            item_key = %request.item_key,
            open_radius = radius.blocking.len(),
            "close refused: the closure radius is open (ADR-0038)"
        );
        return Err(ApiError::with_code(
            StatusCode::CONFLICT,
            format!(
                "item {} has an open closure radius — {} open item(s) are linked to the \
                 observations of its runs: {listing}. Close them first, or retry the close \
                 with force: true to override with this reason",
                request.item_key,
                radius.blocking.len()
            ),
            "close_radius_open",
        ));
    }
    if !radius.blocking.is_empty() && forced {
        // The override is the HUMAN surface (rust-security F1, sprint-70
        // gate): the tool client pins force=false for agents, and the
        // verb refuses the worker principal itself — a run posting
        // {"force": true} directly never bypasses the guardrail the gate
        // exists to make accountable.
        refuse_worker(&auth, "force a close over an open closure radius")?;
    }
    // The close carries the operator/agent verdict, never a prose
    // verdict (work#1776, rolling back work#1552): whether work was
    // done is NOT inferred from the body's prose format — no heading
    // or checkbox read gates this door. The item must exist (404
    // before any tracker or store write); its body is never parsed.
    let tracker = tracker_for(&state, project).await?;
    tracker
        .get(project, &request.item_key)
        .await
        .map_err(tracker_failed)?
        .ok_or_else(|| not_found("work item", &request.item_key))?;
    tracker
        .close(project, &request.item_key, &request.reason)
        .await
        .map_err(tracker_failed)?;
    if let Some(claim) = worker_close_claim {
        // The worker close is merge-complete (stage E): the claim
        // LANDS — the supervisor's land path, moved into the door when
        // its merge arms retired. A failed land fails the close loudly;
        // the tracker item is closed, the claim heals through the
        // reconciler's land retry.
        let landed = state
            .work_store()
            .land(&claim.claim_id, claim.pr_url.as_deref())
            .await
            .map_err(store_error)?;
        best_effort_clear_claim(&state, project, &landed).await;
        if let Err(error) = run_records::append(
            &state,
            claim.run_id,
            PlatformRecord::WorkLanded(WorkLandedRecord {
                claim_id:   landed.claim_id.clone(),
                project_id: landed.project_id.clone(),
                item_key:   landed.item_key.clone(),
            }),
        )
        .await
        {
            tracing::warn!(
                claim_id = %landed.claim_id,
                run_id = %claim.run_id,
                error = ?error,
                "work item close: land record append failed"
            );
        }
    } else {
        // A closed item releases any live claim (DB first, projection
        // second).
        if let Some(claim) = state
            .work_store()
            .active_claim_for_item(&project.project_id, &request.item_key)
            .await
            .map_err(store_error)?
        {
            state
                .work_store()
                .release(&claim.claim_id, "item closed")
                .await
                .map_err(store_error)?;
            best_effort_clear_claim(&state, project, &claim).await;
        }
    }
    let item = tracker
        .get(project, &request.item_key)
        .await
        .map_err(tracker_failed)?
        .ok_or_else(|| not_found("work item", &request.item_key))?;
    if !radius.blocking.is_empty() {
        tracing::warn!(
            item_key = %request.item_key,
            overridden = radius.blocking.len(),
            "close forced over an open closure radius (ADR-0038); the response lists the items"
        );
    }
    // The residual-pointer note (work#1434): the close rode over soft
    // painpoint- and deferred-born links — name them so the landing is
    // visible, the same evidence discipline the forced override carries.
    if !radius.residual.is_empty() {
        tracing::info!(
            item_key = %request.item_key,
            residual = radius.residual.len(),
            "close passed over soft painpoint/deferred-born radius links (work#1434); the \
             response lists the residual pointers"
        );
    }
    Ok(Json(WorkItemCloseResponse {
        item:              api_item(item),
        overridden_radius: if forced { radius.blocking } else { Vec::new() },
        residual_radius:   radius.residual,
    })
    .into_response())
}

/// The closure radius as its own read (ADR-0039 stage D): the SAME
/// computation the close gate enforces, served for the adjudicator's
/// fast path (the trivial case demands an empty radius) and the
/// operator. One implementation, two readers.
async fn get_work_item_radius(
    auth: RequiredRunManagementActor,
    RequestAuth(auth_slot): RequestAuth,
    State(state): State<Arc<AppState>>,
    Path((project_id, item_key)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let caller = resolve_caller_project(&state, &auth, &auth_slot, &project_id).await?;
    let project = caller.project();
    let tracker = tracker_for(&state, project).await?;
    let item = tracker
        .get(project, &item_key)
        .await
        .map_err(tracker_failed)?
        .ok_or_else(|| ApiError::not_found("Work item not found."))?;
    let radius = closure_radius(&state, project, &item_key).await?;
    Ok(Json(WorkItemRadiusResponse {
        item:     api_item(item),
        radius:   radius.blocking,
        residual: radius.residual,
    })
    .into_response())
}

/// The comment READ verb (ADR-0039 stage D part 2, denkhaus/work#1107):
/// a work item's comments, oldest first — the ANSWER CHANNEL for parked
/// runs. The adjudicator parks a policy fork as a `parked-fork:` note on
/// the run; the operator answers on the work item; the next pass reads
/// the answer here. Same authorization and item-existence gate as the
/// radius read: the project's workers may read; comment writing is the
/// human's surface (tracker/UI) or the supervisor write door below
/// (denkhaus/work#1753), which provenance-marks every comment it lands.
async fn list_work_item_comments(
    auth: RequiredRunManagementActor,
    RequestAuth(auth_slot): RequestAuth,
    State(state): State<Arc<AppState>>,
    Path((project_id, item_key)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let caller = resolve_caller_project(&state, &auth, &auth_slot, &project_id).await?;
    let project = caller.project();
    let tracker = tracker_for(&state, project).await?;
    tracker
        .get(project, &item_key)
        .await
        .map_err(tracker_failed)?
        .ok_or_else(|| ApiError::not_found("Work item not found."))?;
    let comments = tracker
        .list_comments(project, &item_key)
        .await
        .map_err(tracker_failed)?;
    // `WorkItemComment` IS the port's type (the `with_replacement`
    // contract, AGENTS.md API type ownership): no adapter, the wire
    // shape is the canonical shape.
    Ok(Json(WorkItemCommentList { comments }).into_response())
}

/// The comment WRITE verb (denkhaus/work#1753, ADR-0056): one comment on
/// a work item through the server-side tracker-provider write. The
/// actor is a user or a supervisor worker (the full-access Ask Fabro
/// supervisor's registry grants the tool twin `fabro_work_comment_create`);
/// a plain run worker is refused — reading stays open to every worker,
/// writing is the supervisor's and the human's. The tracker posts under
/// the forge account whatever credentials the server holds, so the body
/// carries a MANDATORY machine-readable provenance block naming the
/// acting principal — stamped HERE, never trusted from the caller: the
/// body the caller sends is prose, the marking is the door's.
async fn create_work_item_comment(
    auth: RequiredSupervisorActor,
    RequestAuth(auth_slot): RequestAuth,
    State(state): State<Arc<AppState>>,
    Path((project_id, item_key)): Path<(String, String)>,
    Json(request): Json<WorkItemCommentCreateRequest>,
) -> Result<Response, ApiError> {
    let caller =
        resolve_caller_project_for_principal(&state, &auth.0, &auth_slot, &project_id).await?;
    let project = caller.project();
    let tracker = tracker_for(&state, project).await?;
    tracker
        .get(project, &item_key)
        .await
        .map_err(tracker_failed)?
        .ok_or_else(|| ApiError::not_found("Work item not found."))?;
    let body = request.body.trim();
    if body.is_empty() {
        return Err(ApiError::bad_request(
            "comment body must not be blank; write the answer the item's channel needs",
        ));
    }
    let marked = provenance_marked_body(body, &auth.0);
    tracker
        .comment(project, &item_key, &marked)
        .await
        .map_err(tracker_failed)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// The provenance block every comment written through the write door
/// carries (denkhaus/work#1753): a trailing `via fabro …` block naming
/// the acting principal. The forge author is the server's tracker
/// account for every comment this door lands, so the body itself must
/// name the actor behind it — humans and gears read the author from the
/// comment text. Server-stamped by construction: no caller-supplied
/// body reaches the tracker without the block.
fn provenance_marked_body(body: &str, principal: &fabro_types::Principal) -> String {
    let actor = match principal {
        fabro_types::Principal::User(user) => format!("fabro user {}", user.login),
        fabro_types::Principal::Worker { run_id } => {
            format!("fabro supervisor, worker run {run_id}")
        }
        _ => "fabro".to_string(),
    };
    format!("{body}\n\n---\nvia {actor}")
}

#[cfg(test)]
mod comment_write_tests {
    use fabro_types::test_support::test_principal;
    use fabro_types::{Principal, RunId};

    use super::provenance_marked_body;

    /// Every principal shape the door serves gets the mandatory block:
    /// the prose rides first, untouched, and the trailing `via fabro`
    /// line names the actor — the marking is machine-readable by the
    /// fixed `---` + `via fabro` prefix (denkhaus/work#1753).
    #[test]
    fn every_actor_gets_the_machine_readable_provenance_block() {
        let user = test_principal();
        let Principal::User(ref expected_user) = user else {
            panic!("the fixture principal is a user");
        };
        let marked = provenance_marked_body("exempt — the residual ships as-is", &user);
        assert!(
            marked.starts_with("exempt — the residual ships as-is\n\n---\nvia fabro user "),
            "the prose rides first and the block follows: {marked}"
        );
        assert!(
            marked.ends_with(&format!("via fabro user {}", expected_user.login)),
            "the block names the user's login: {marked}"
        );

        let run_id = RunId::new();
        let worker = Principal::Worker { run_id };
        let marked = provenance_marked_body("an answer", &worker);
        assert_eq!(
            marked,
            format!("an answer\n\n---\nvia fabro supervisor, worker run {run_id}"),
            "the worker block names the supervisor's run anchor"
        );
    }
}

/// The closure radius of one work item (ADR-0038), split blocking vs
/// residual (work#1434): the OPEN work items linked to the observation
/// records discovered in the item's runs — item → runs (the whole claim
/// history: the claim store is the authority, WorkClaimed records are
/// audit) → their `observation.recorded` records → the links' items,
/// minus the item itself (an item linked to its own run's observations
/// is a self-loop, never a self-block). One level: "transitive" names
/// the multi-edge chain through runs and observations, never recursion
/// into the radius items' own radii.
///
/// Soft residuals (work#1434 demand 2): a link riding a
/// PAINPOINT-category observation is a painpoint disposition — an
/// independent follow-up ask, never an obligation on the parent — so an
/// item linked ONLY through painpoint observations is a RESIDUAL
/// pointer: it never blocks the close, it rides the radius read and the
/// close response as the residual-pointer note. An item with any link
/// through a non-painpoint record (a note, or a record the store could
/// not resolve — conservative) still BLOCKS.
///
/// The observation read degrades to empty on a store failure (with a
/// warn): the radius must never wedge closes on a transient read error —
/// the same degrade-to-close philosophy the closeout's advisory arms
/// use. The links themselves live in the work store beside the claims;
/// a failure there propagates (it is the same database the claim check
/// just read).
struct ClosureRadius {
    /// Open linked items that refuse the close (ADR-0038's gate).
    blocking: Vec<ApiWorkItem>,
    /// Open linked items linked only through painpoint observations —
    /// soft pointers the close rides over with a note (work#1434).
    residual: Vec<ApiWorkItem>,
}

async fn closure_radius(
    state: &Arc<AppState>,
    project: &WorkProject,
    item_key: &str,
) -> Result<ClosureRadius, ApiError> {
    let runs = state
        .work_store()
        .runs_for_item(&project.project_id, item_key)
        .await
        .map_err(store_error)?;
    // The (run, seq) → category map the soft/residual split keys on: a
    // link rides the category of ITS observation record. A record that
    // failed to read is absent — its links stay conservative blockers.
    let mut categories: HashMap<(RunId, u64), fabro_types::ObservationCategory> = HashMap::new();
    let mut observations = Vec::new();
    for run_id in &runs {
        match state
            .stores
            .run_summaries
            .platform_records()
            .read_kind(run_id, PlatformRecordKind::ObservationRecorded)
            .await
        {
            Ok(records) => {
                for stored in &records {
                    if let PlatformRecord::ObservationRecorded(record) = &stored.record {
                        categories.insert((*run_id, stored.seq), record.category);
                    }
                    observations.push((*run_id, stored.seq));
                }
            }
            Err(error) => {
                tracing::warn!(
                    run_id = %run_id,
                    error = %error,
                    "observation record read failed; the radius degrades to the links it can see"
                );
            }
        }
    }
    let links = state
        .work_store()
        .linked_items_for_observations(&project.project_id, &observations)
        .await
        .map_err(store_error)?;
    // Partition by item: blocking wins ties (one note or
    // unknown-category link makes the item a blocker; painpoint- and
    // deferred-born links are soft residuals), self-loops drop.
    let mut blocking_keys: Vec<String> = Vec::new();
    let mut residual_keys: Vec<String> = Vec::new();
    for link in links {
        if link.item_key == item_key {
            continue;
        }
        let soft = matches!(
            categories.get(&(link.run_id, link.seq)),
            Some(
                fabro_types::ObservationCategory::Painpoint
                    | fabro_types::ObservationCategory::Deferred
            )
        );
        let list = if soft {
            &mut residual_keys
        } else {
            &mut blocking_keys
        };
        if !list.contains(&link.item_key) {
            list.push(link.item_key);
        }
    }
    // A residual candidate that also blocks demotes: remove it from the
    // residual list when a blocking link names the same item.
    residual_keys.retain(|key| !blocking_keys.contains(key));
    blocking_keys.sort_unstable();
    residual_keys.sort_unstable();
    if blocking_keys.is_empty() && residual_keys.is_empty() {
        return Ok(ClosureRadius {
            blocking: Vec::new(),
            residual: Vec::new(),
        });
    }
    let tracker = tracker_for(state, project).await?;
    let resolve = |keys: Vec<String>| {
        let tracker = &tracker;
        let project = &project;
        async move {
            let mut items = Vec::new();
            for key in &keys {
                if let Some(item) = tracker.get(project, key).await.map_err(tracker_failed)? {
                    if item.state == "open" {
                        items.push(api_item(item));
                    }
                }
            }
            Ok::<Vec<ApiWorkItem>, ApiError>(items)
        }
    };
    Ok(ClosureRadius {
        blocking: resolve(blocking_keys).await?,
        residual: resolve(residual_keys).await?,
    })
}

/// Link a work item to an observation record (ADR-0038): the user-only
/// backfill/bench surface. Worker principals are refused — the same
/// posture as the lane move; the run-end hook writes links internally
/// server-side when it lands.
async fn link_observation(
    auth: RequiredRunManagementActor,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<String>,
    Json(request): Json<WorkObservationLinkRequest>,
) -> Result<Response, ApiError> {
    refuse_worker(&auth, "write observation links")?;
    let project = resolve_project(&state, &auth.0, &project_id).await?;
    let run_id = parse_link_run_id(&request.run_id)?;
    let seq = u64::from(request.seq);
    let outcome = state
        .work_store()
        .link_observation(&project.project_id, &request.item_key, &run_id, seq)
        .await
        .map_err(store_error)?;
    // The write door's materialization (work#1385): a NEW link changes
    // the record's derived state — re-derive it once and store it beside
    // the record. An already-linked pair changed nothing; the state the
    // first write materialized stands.
    if outcome == fabro_work::LinkOutcome::Linked {
        super::observation_triage::rederive_and_materialize(&state, &run_id, seq).await;
    }
    Ok(Json(WorkObservationLinkResponse {
        outcome:  match outcome {
            fabro_work::LinkOutcome::Linked => WorkObservationLinkOutcome::Linked,
            fabro_work::LinkOutcome::AlreadyLinked => WorkObservationLinkOutcome::AlreadyLinked,
        },
        item_key: request.item_key,
        run_id:   request.run_id,
        seq:      i64::try_from(seq).unwrap_or(i64::MAX),
    })
    .into_response())
}

/// Remove one observation link — user-only, like link. Unlinking an
/// absent pair is `removed: false`, never an error.
async fn unlink_observation(
    auth: RequiredRunManagementActor,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<String>,
    Json(request): Json<WorkObservationLinkRequest>,
) -> Result<Response, ApiError> {
    refuse_worker(&auth, "write observation links")?;
    let project = resolve_project(&state, &auth.0, &project_id).await?;
    let run_id = parse_link_run_id(&request.run_id)?;
    let removed = state
        .work_store()
        .unlink_observation(
            &project.project_id,
            &request.item_key,
            &run_id,
            u64::from(request.seq),
        )
        .await
        .map_err(store_error)?;
    // The write door's materialization (work#1385): the record may have
    // lost its last link — its derived state re-derives from whatever
    // links and decision remain. Removing an absent pair changed
    // nothing.
    if removed {
        super::observation_triage::rederive_and_materialize(
            &state,
            &run_id,
            u64::from(request.seq),
        )
        .await;
    }
    Ok(Json(WorkObservationUnlinkResponse { removed }).into_response())
}

/// The link surface is a USER operation: a worker principal is refused
/// before any store call (the lane-move posture, denkhaus/work#1065).
fn refuse_worker(auth: &RequiredRunManagementActor, action: &str) -> Result<(), ApiError> {
    if let fabro_types::Principal::Worker { run_id } = &auth.0 {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            format!("observation links are a user operation — run {run_id} may not {action}"),
        ));
    }
    Ok(())
}

fn parse_link_run_id(run_id: &str) -> Result<RunId, ApiError> {
    run_id.parse::<RunId>().map_err(|err| {
        ApiError::bad_request(format!("invalid runId for the observation link: {err}"))
    })
}

async fn update_work_item(
    auth: RequiredRunManagementActor,
    RequestAuth(auth_slot): RequestAuth,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<String>,
    Json(request): Json<WorkItemUpdateRequest>,
) -> Result<Response, ApiError> {
    if request.title.as_deref().map_or("", str::trim).is_empty()
        && request.body.as_deref().map_or("", str::trim).is_empty()
    {
        return Err(ApiError::bad_request(
            "work item update needs a title or a body",
        ));
    }
    let caller = resolve_caller_project(&state, &auth, &auth_slot, &project_id).await?;
    let project = caller.project();
    // Workers edit only items they hold a live claim on — spec
    // corrections happen while the run works the item
    // (denkhaus/work#991).
    require_claim_held_by_run(&state, &caller, &request.item_key).await?;
    let tracker = tracker_for(&state, project).await?;
    let title = request
        .title
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let body = request
        .body
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let item = tracker
        .update(project, &request.item_key, title, body)
        .await
        .map_err(tracker_failed)?;
    Ok(Json(api_item(item)).into_response())
}

/// The lane move is a USER operation (denkhaus/work#1065): the tranche
/// model's session move, never an agent-run capability — a worker
/// principal is refused before any store or tracker call, so the run
/// tools never carry lane assignment.
async fn lane_work_item(
    auth: RequiredRunManagementActor,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<String>,
    Json(request): Json<WorkItemLaneRequest>,
) -> Result<Response, ApiError> {
    if let fabro_types::Principal::Worker { run_id } = &auth.0 {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            format!("lane assignment is a user operation — run {run_id} may not move lanes"),
        ));
    }
    let project = resolve_project(&state, &auth.0, &project_id).await?;
    // Same validation posture as `--lane` on create (the CLI's
    // `lane_label`): an unknown lane is refused, naming the declared
    // lanes, so a typo never silently unlans the item.
    if let Some(lane) = request.lane.as_deref() {
        if !project.lane_labels.contains_key(lane) {
            let declared = if project.lane_labels.is_empty() {
                "none declared".to_string()
            } else {
                let mut lanes: Vec<&str> = project.lane_labels.keys().map(String::as_str).collect();
                lanes.sort_unstable();
                lanes.join(", ")
            };
            return Err(ApiError::bad_request(format!(
                "work project {} declares no lane {lane:?} (declared lanes: {declared})",
                project.project_id
            )));
        }
    }
    let tracker = tracker_for(&state, &project).await?;
    let item = tracker
        .set_lane(&project, &request.item_key, request.lane.as_deref())
        .await
        .map_err(tracker_failed)?;
    Ok(Json(api_item(item)).into_response())
}

/// The operator lock door (denkhaus/work#1420): `lock` places the lock,
/// `unlock` lifts it. USER operations (the lane-move posture): the lock
/// is the human surface — a worker principal is refused before any store
/// or tracker call, so the run tools never carry it. The lock rides the
/// store's lock table (never a tracker label), so it survives tracker
/// round-trips; the lane stays untouched by both verbs. The lock's
/// enforcement lives in the claim path: the pool filter (the
/// stale-basis-skip layer) and the grant door's refusal.
async fn lock_work_item(
    auth: RequiredRunManagementActor,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<String>,
    Json(request): Json<WorkItemLockRequest>,
) -> Result<Response, ApiError> {
    if let fabro_types::Principal::Worker { run_id } = &auth.0 {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            format!("the item lock is a user operation — run {run_id} may not lock items"),
        ));
    }
    let project = resolve_project(&state, &auth.0, &project_id).await?;
    let tracker = tracker_for(&state, &project).await?;
    // The lock names a real item: an unknown key is a 404, not a lock
    // row pointing into the void (the close door's item gate).
    let item = tracker
        .get(&project, &request.item_key)
        .await
        .map_err(tracker_failed)?
        .ok_or_else(|| not_found("work item", &request.item_key))?;
    // Refused while the item carries a live claim (the message names
    // it): the lock is for items no run owns. Idempotent for an
    // already-locked item.
    state
        .work_store()
        .lock_item(&project.project_id, &request.item_key)
        .await
        .map_err(store_error)?;
    tracing::info!(
        project = %project.project_id,
        item_key = %request.item_key,
        "operator lock placed"
    );
    Ok(Json(stamp_lock(api_item(item), true)).into_response())
}

/// The lock door's lift (denkhaus/work#1420): the item becomes grantable
/// again; the lane is untouched. Unlocking an unlocked item succeeds —
/// the response just reports the item unlocked.
async fn unlock_work_item(
    auth: RequiredRunManagementActor,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<String>,
    Json(request): Json<WorkItemLockRequest>,
) -> Result<Response, ApiError> {
    if let fabro_types::Principal::Worker { run_id } = &auth.0 {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            format!("the item lock is a user operation — run {run_id} may not unlock items"),
        ));
    }
    let project = resolve_project(&state, &auth.0, &project_id).await?;
    let tracker = tracker_for(&state, &project).await?;
    let item = tracker
        .get(&project, &request.item_key)
        .await
        .map_err(tracker_failed)?
        .ok_or_else(|| not_found("work item", &request.item_key))?;
    let removed = state
        .work_store()
        .unlock_item(&project.project_id, &request.item_key)
        .await
        .map_err(store_error)?;
    tracing::info!(
        project = %project.project_id,
        item_key = %request.item_key,
        removed,
        "operator lock lifted"
    );
    Ok(Json(stamp_lock(api_item(item), false)).into_response())
}

/// The refresh door of the read-view materialization (ADR-0050):
/// force-load from the forge and re-materialize — one item when the
/// body names one, the project's whole universe otherwise. The explicit
/// door for foreign edits made directly at the forge; ordinary reads
/// stay write-invalidated only. User-only: the door spends forge quota,
/// and a run never needs it (its own writes already moved the view).
async fn refresh_work_item_view(
    auth: RequiredRunManagementActor,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<String>,
    Json(request): Json<WorkItemRefreshRequest>,
) -> Result<Response, ApiError> {
    if let fabro_types::Principal::Worker { run_id } = &auth.0 {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            format!("the view refresh is a user operation — run {run_id} may not refresh it"),
        ));
    }
    let project = resolve_project(&state, &auth.0, &project_id).await?;
    let item_key = request.item_key.as_deref().map(str::trim);
    if item_key == Some("") {
        return Err(ApiError::bad_request(
            "itemKey must not be blank; omit it to refresh the whole project",
        ));
    }
    let tracker = state
        .materialized_work_tracker(&project)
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
        })?;
    let report = match item_key {
        Some(item_key) => tracker.refresh_item(&project, item_key).await,
        None => tracker.refresh_project(&project).await,
    }
    .map_err(tracker_failed)?;
    tracing::info!(
        project = %project.project_id,
        item_key = item_key,
        refreshed = report.refreshed,
        changed = report.changed,
        complete = report.complete,
        "work-item view refreshed"
    );
    Ok(Json(WorkItemRefreshResponse {
        refreshed: i64::try_from(report.refreshed).unwrap_or(i64::MAX),
        changed:   i64::try_from(report.changed).unwrap_or(i64::MAX),
        complete:  report.complete,
    })
    .into_response())
}

/// Stamps the operator-lock badge (denkhaus/work#1420) onto a served
/// item: the lock lives in the store, not the tracker, so the
/// tracker-shaped item cannot carry it. The read doors stamp through
/// [`served_items`]; this direct form is for the WRITE doors that just
/// placed or lifted the lock and answer their own mutation truthfully
/// without re-reading the store.
fn stamp_lock(item: ApiWorkItem, locked: bool) -> ApiWorkItem {
    ApiWorkItem {
        locked: Some(locked),
        ..item
    }
}

/// The served-item read path (denkhaus/work#1420, work#1488): ONE
/// overlay of the operator-lock badge onto a page of tracker-shaped
/// items. The lock lives in the store beside the claims, so the lock
/// set is read once here and every item is stamped from it — the list
/// door holds no overlay of its own, and a door served through this
/// path cannot forget the badge: an unlocked item answers
/// `locked: false`, never silence.
async fn served_items(
    state: &AppState,
    project: &WorkProject,
    items: Vec<WorkItem>,
) -> Result<Vec<ApiWorkItem>, ApiError> {
    let locked_items: std::collections::HashSet<String> = state
        .work_store()
        .locked_items(&project.project_id)
        .await
        .map_err(store_error)?
        .into_iter()
        .collect();
    Ok(items
        .into_iter()
        .map(|item| {
            let locked = locked_items.contains(&item.item_key);
            stamp_lock(api_item(item), locked)
        })
        .collect())
}

/// The single-item form of [`served_items`]: the same one-overlay read
/// path for the single-item doors, so a key-addressed fetch answers the
/// badge exactly as the listing does.
async fn served_item(
    state: &AppState,
    project: &WorkProject,
    item: WorkItem,
) -> Result<ApiWorkItem, ApiError> {
    let mut served = served_items(state, project, vec![item]).await?;
    Ok(served.pop().expect("one served item per input item"))
}

async fn claim_next(
    auth: RequiredRunManagementActor,
    RequestAuth(auth_slot): RequestAuth,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<String>,
    Json(request): Json<WorkClaimNextRequest>,
) -> Result<Response, ApiError> {
    let run_id = request
        .run_id
        .parse::<RunId>()
        .map_err(|err| ApiError::bad_request(format!("invalid runId: {err}")))?;
    let caller = resolve_caller_project(&state, &auth, &auth_slot, &project_id).await?;
    // Workers claim next in their own project for their OWN run only
    // (denkhaus/work#991): a foreign body runId is refused loudly.
    let run_id = bind_granted_run_id(&caller, run_id)?;
    let project = caller.project();
    let tracker = state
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
        })?;
    let items = tracker
        .list(project, WorkItemFilter {
            lane:      Some(request.lane.clone()),
            // The claim pool reads OPEN items on one bounded page
            // (work#1488): `Open` is the claimable reality, not `All`.
            limit:     work_claim_pool::CLAIM_POOL.page,
            query:     None,
            label:     None,
            priority:  None,
            page:      1,
            state:     work_claim_pool::CLAIM_POOL.state,
            sort:      None,
            direction: SortDirection::default(),
        })
        .await
        .map_err(tracker_failed)?;
    let live_claims: std::collections::HashMap<String, fabro_work::WorkClaim> = state
        .work_store()
        .active_claims(&project.project_id)
        .await
        .map_err(store_error)?
        .into_iter()
        .map(|claim| (claim.item_key.clone(), claim))
        .collect();
    let mut claimed: std::collections::HashSet<String> = live_claims.keys().cloned().collect();

    // Misroute skip (denkhaus/work#1179): a run that released an item —
    // misroute, stale basis, planner skip — is never re-granted the same
    // item for the rest of the run's lifetime (denkhaus/work#1186); a
    // windowed skip expired under runs that outlive the window and
    // re-served every released item in a release-and-ask livelock.
    // Without the skip the lane head cycles over items no run of the
    // lane can land and never surfaces the lower-priority landable
    // candidates; with it, a run that declined every open lane item
    // gets an empty claim. The skip is per run; another run stays free
    // to claim the skipped item.
    let released_by_run = state
        .work_store()
        .released_claims_of_run(&run_id)
        .await
        .map_err(store_error)?;
    claimed.extend(released_by_run.into_iter().map(|claim| claim.item_key));

    // Durable stale-basis skip (denkhaus/work#1377): an item whose
    // LATEST release is a stale-basis verdict stays out of the pool —
    // the per-run skip above deliberately does not protect other runs
    // (#1186), so the next lap would otherwise re-offer, re-verify, and
    // re-burn a full run on a landed-but-open item until the human
    // triage closes it. The verdict expires when the ITEM moves past it
    // (any touch bumps `updated_at`; an unknown timestamp counts as
    // unmoved — suppressing a possibly actionable item is the cheap
    // error, re-burning a run is the expensive one) and dies with the
    // item's closure. The human triage close stays the only way the
    // item leaves the tracker.
    let stale_basis = state
        .work_store()
        .stale_basis_verdicts(&project.project_id)
        .await
        .map_err(store_error)?;

    // Operator lock door (denkhaus/work#1420): an item carrying an
    // operator-held lock is not grantable — regardless of lane, with no
    // expiry (the operator lifts it). The same pool layer as the
    // stale-basis skip above; the grant door's own refusal (the store's
    // `grant`) is the second net. The lane is untouched by the lock, so
    // the item still lists under its lane for re-routing decisions.
    let locked_items: std::collections::HashSet<String> = state
        .work_store()
        .locked_items(&project.project_id)
        .await
        .map_err(store_error)?
        .into_iter()
        .collect();

    // Lane backpressure (fabro-4580, ADR-0032): a lane grants only when its
    // open run PRs are drained. Cap 0 = refuse while ANY claim of the lane
    // awaits merge; the scheduler cannot fire a second overlapping run past
    // the grant even when it forgets the guard.
    let awaiting_merge = state
        .work_store()
        .active_claims_of_lane(&project.project_id, &request.lane)
        .await
        .map_err(store_error)?
        .into_iter()
        .filter(|claim| claim.state == ClaimState::AwaitingMerge)
        .count();
    if awaiting_merge > usize::try_from(project.backpressure_open_pr_cap.max(0)).unwrap_or(0) {
        let blocking = state
            .work_store()
            .active_claims_of_lane(&project.project_id, &request.lane)
            .await
            .map_err(store_error)?
            .into_iter()
            .find(|claim| claim.state == ClaimState::AwaitingMerge);
        let blocking_item = match blocking.as_ref() {
            Some(claim) => tracker.get(project, &claim.item_key).await.ok().flatten(),
            None => None,
        };
        return Ok(Json(WorkClaimNextResponse {
            outcome: WorkClaimNextOutcome::Blocked,
            claim:   blocking.map(api_claim).transpose()?,
            item:    blocking_item.map(api_item),
        })
        .into_response());
    }

    for item in items {
        if locked_items.contains(&item.item_key) {
            tracing::debug!(
                item_key = %item.item_key,
                "work pool: candidate item carries an operator lock; skipped (work#1420)"
            );
            continue;
        }
        if claimed.contains(&item.item_key) {
            // The claim-hold arm of the pool policy (denkhaus/work#1457,
            // ADR-0045 P1): a candidate whose live claim HOLDS stays out
            // of the pool — the park pin included (work#1419,
            // work#1448): a parked `human_needed` run's claim yields to
            // nothing but its operator's disposition, never to a fresh
            // lap's grant (the production burn on denkhaus/work#1312).
            // A live claim whose hold has lapsed (`hold_reason` answers
            // None — a refused verdict or the failed family's
            // pre-verdict release, denkhaus/work#1620, pending the
            // reconciler's heal)
            // falls through to the grant attempt: the ledger stays the
            // arbiter (ADR-0032 decision 2) and the unique index refuses
            // a true collision. Released-by-run entries in `claimed` are
            // the misroute skip (#1179/#1186) — no hold to consult.
            if let Some(claim) = live_claims.get(&item.item_key) {
                if live_claim_holds(&state, claim).await {
                    continue;
                }
            } else {
                continue;
            }
        }
        if let Some(released_at) = stale_basis.get(&item.item_key) {
            let moved_past = item
                .updated_at
                .is_some_and(|updated| updated > *released_at);
            if !moved_past {
                continue;
            }
        }
        match state
            .work_store()
            .grant(&GrantRequest {
                project_id: project.project_id.clone(),
                item_key: item.item_key.clone(),
                run_id,
                lane: request.lane.clone(),
            })
            .await
            .map_err(store_error)?
        {
            GrantOutcome::Granted(claim) => {
                // The claim committed; the tracker projection is eventual. A
                // failed projection enqueues the durable outbox job.
                if let Err(error) = tracker
                    .project_claim(project, &item.item_key, &claim.run_id.to_string())
                    .await
                {
                    tracing::warn!(
                        claim_id = %claim.claim_id,
                        error = %error,
                        "tracker claim projection failed; queued for retry"
                    );
                    let _ = state
                        .work_store()
                        .enqueue(
                            "claim.projected",
                            serde_json::json!({
                                "claim_id": claim.claim_id,
                                "project_id": claim.project_id,
                                "item_key": claim.item_key,
                                "run_id": claim.run_id.to_string(),
                            }),
                            &format!("claim-projected:{}:granted", claim.claim_id),
                        )
                        .await;
                } else {
                    // The write-through door records what the forge just
                    // proved (denkhaus/work#1857): an unset marker would
                    // read as "never projected" and put the reconciler's
                    // healing sweep back on the forge for this claim. The
                    // grant's own outbox job still drains and marks, so a
                    // failed marker write here is logged, not fatal.
                    if let Err(error) = state
                        .work_store()
                        .mark_label_projected(&claim.claim_id, chrono::Utc::now())
                        .await
                    {
                        tracing::warn!(
                            claim_id = %claim.claim_id,
                            error = ?error,
                            "tracker claim projection marker write failed; the outbox job marks on drain"
                        );
                    }
                }
                append_work_record(
                    &state,
                    run_id,
                    PlatformRecord::WorkClaimed(WorkClaimedRecord {
                        claim_id:   claim.claim_id.clone(),
                        project_id: claim.project_id.clone(),
                        item_key:   claim.item_key.clone(),
                        lane:       claim.lane.clone(),
                    }),
                )
                .await;
                return Ok(Json(WorkClaimNextResponse {
                    outcome: WorkClaimNextOutcome::Granted,
                    claim:   Some(api_claim(claim)?),
                    item:    Some(api_item(item)),
                })
                .into_response());
            }
            GrantOutcome::AlreadyHeld(claim) => {
                let held_item = tracker
                    .get(project, &claim.item_key)
                    .await
                    .ok()
                    .flatten()
                    .or(Some(item));
                return Ok(Json(WorkClaimNextResponse {
                    outcome: WorkClaimNextOutcome::AlreadyHeld,
                    claim:   Some(api_claim(claim)?),
                    item:    held_item.map(api_item),
                })
                .into_response());
            }
            GrantOutcome::Conflict(_) => {
                claimed.insert(item.item_key.clone());
            }
        }
    }

    // The loop skips every candidate when this run already holds an item.
    if let Some(claim) = state
        .work_store()
        .active_claim_for_run(&run_id)
        .await
        .map_err(store_error)?
    {
        let held_item = tracker.get(project, &claim.item_key).await.ok().flatten();
        return Ok(Json(WorkClaimNextResponse {
            outcome: WorkClaimNextOutcome::AlreadyHeld,
            claim:   Some(api_claim(claim)?),
            item:    held_item.map(api_item),
        })
        .into_response());
    }

    Ok(Json(WorkClaimNextResponse {
        outcome: WorkClaimNextOutcome::Empty,
        claim:   None,
        item:    None,
    })
    .into_response())
}

/// The pool policy's hold classification for one live claim
/// (denkhaus/work#1457): fetches the owning run's status and its latest
/// merge verdict, then asks the claim-hold seam (`fabro_work::hold_reason`).
/// `true` = the claim holds and the item stays out of the pool. A run the
/// store cannot serve counts as holding: the reconciler's orphan grace
/// owns that release, and the pool never races a claim it cannot classify.
async fn live_claim_holds(state: &AppState, claim: &fabro_work::WorkClaim) -> bool {
    let Some(projection) = super::super::run_records::projection(state, claim.run_id)
        .await
        .ok()
        .flatten()
    else {
        tracing::debug!(
            claim_id = %claim.claim_id,
            run_id = %claim.run_id,
            item_key = %claim.item_key,
            "work pool: candidate's claim names a run without a served projection; holding"
        );
        return true;
    };
    let verdict = super::super::work_reconciler::merge_verdict_of_run(state, claim.run_id).await;
    match fabro_work::hold_reason(claim, projection.status, verdict) {
        Some(reason) => {
            tracing::debug!(
                claim_id = %claim.claim_id,
                run_id = %claim.run_id,
                item_key = %claim.item_key,
                hold = %reason,
                "work pool: candidate item is claimed and holds"
            );
            true
        }
        None => false,
    }
}

/// Append a work record to the run's stream, best effort: the claim in the
/// store is the authority; the record is audit. A failed append is logged,
/// never fatal to the claim path.
async fn append_work_record(state: &Arc<AppState>, run_id: RunId, record: PlatformRecord) {
    if let Err(error) = super::super::run_records::append(state, run_id, record).await {
        tracing::warn!(run_id = %run_id, error = %error, "work record append failed");
    }
}

async fn retrieve_work_item(
    auth: RequiredRunManagementActor,
    RequestAuth(auth_slot): RequestAuth,
    State(state): State<Arc<AppState>>,
    Path(project_id): Path<String>,
    ExtraQuery(params): ExtraQuery<WorkItemKeyQuery>,
) -> Result<Response, ApiError> {
    let item_key = params
        .item_key
        .ok_or_else(|| ApiError::bad_request("itemKey is required"))?;
    // Workers read their own project's items only (denkhaus/work#991).
    let caller = resolve_caller_project(&state, &auth, &auth_slot, &project_id).await?;
    let project = caller.project();
    let tracker = tracker_for(&state, project).await?;
    let item = tracker
        .get(project, &item_key)
        .await
        .map_err(tracker_failed)?
        .ok_or_else(|| not_found("work item", &item_key))?;
    Ok(Json(served_item(&state, project, item).await?).into_response())
}

#[derive(Debug, Default, serde::Deserialize)]
struct WorkItemKeyQuery {
    #[serde(rename = "itemKey")]
    item_key: Option<String>,
}

async fn load_project(state: &Arc<AppState>, project_id: &str) -> Result<WorkProject, ApiError> {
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

/// Loads the claim AND binds it to the caller in one step — the
/// transition/release twins share exactly this shape (code-review
/// sprint 55+56 finding: one helper instead of two inline copies), and
/// the binding runs BEFORE any store mutation.
async fn load_bound_claim(
    state: &Arc<AppState>,
    auth: &RequiredRunManagementActor,
    claim_id: &str,
) -> Result<WorkClaim, ApiError> {
    validate_claim_id(claim_id)?;
    let claim = state
        .work_store()
        .claim(claim_id)
        .await
        .map_err(store_error)?
        .ok_or_else(|| not_found("work claim", claim_id))?;
    bind_claim_to_caller(auth, &claim)?;
    Ok(claim)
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

/// Whether the latest `merge=verified` verdict on a run was written by a
/// CLOSE-AUTHORIZED workflow (denkhaus/work#1968): the provenance check
/// of the verified arm below. The verdict record names its writer
/// (`by_run`); the writer's workflow must declare `work_item_close` —
/// the adjudicator's declaration, never its name. A record no run
/// wrote, or one a workflow without the grant wrote, vouches for
/// nothing. A writer whose projection cannot be read is logged and
/// refuses the same way: the door fails closed on provenance.
async fn verified_by_close_authorized_writer(
    state: &Arc<AppState>,
    claim_run: &RunId,
) -> Result<bool, ApiError> {
    let record = state
        .stores
        .run_summaries
        .platform_records()
        .latest_verdict_record_of_run(fabro_types::OrchestrationField::Merge, claim_run)
        .await
        .map_err(|error| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("reading the merge verdict record failed: {error}"),
            )
        })?;
    let Some(record) = record else {
        return Ok(false);
    };
    if record.verdict != fabro_types::OrchestrationVerdict::Verified {
        return Ok(false);
    }
    let Some(writer) = record.by_run else {
        // No run wrote it (a server-side or operator write): nobody
        // vouched.
        return Ok(false);
    };
    match super::orchestration::grants_for_writer(state, &writer).await {
        Ok(grants) => Ok(grants.work_item_close),
        Err(_unresolvable_writer) => {
            tracing::warn!(
                claim_run_id = %claim_run,
                writer_run_id = %writer,
                "close refused: the verified verdict's writer run does not resolve"
            );
            Ok(false)
        }
    }
}

/// Resolve the worker-close authority (ADR-0039 stage E, decision 6 as
/// amended by denkhaus/work#1968). `Ok(None)` is the user path
/// (unchanged). A worker's workflow must declare the `work_item_close`
/// grant (ADR-0052) AND the item's claim must belong to a run that
/// settled under one of two arms — the returned claim is the one the
/// close will LAND:
///
/// - merge-complete: the claim run's `closable` verdict is `enabled` (the
///   merger integrated and smoked the pull request);
/// - adjudicator-verified: the claim run's latest `merge` verdict is
///   `verified`, written by a run of a workflow that declares `work_item_close`
///   — the adjudicator verified the run's park against the tree (the demand
///   already satisfied, the basis stale). The provenance is the VERDICT
///   RECORD's; a note on the run, the lap's own journal included, is never the
///   marker.
///
/// Every other worker shape refuses, teaching the rule it broke.
async fn worker_close_authority(
    state: &Arc<AppState>,
    auth: &RequiredRunManagementActor,
    project: &WorkProject,
    item_key: &str,
) -> Result<Option<WorkClaim>, ApiError> {
    let fabro_types::Principal::Worker { run_id } = &auth.0 else {
        return Ok(None);
    };
    if !super::orchestration::grants_for_writer(state, run_id)
        .await?
        .work_item_close
    {
        return Err(ApiError::with_code(
            StatusCode::FORBIDDEN,
            "only a run whose workflow declares `work_item_close = true` under `[run.grants]` \
             closes work items — a run never closes its own item; the closing pass closes it \
             once another run enabled closable or verified the park (ADR-0039 decisions 1 \
             and 6, ADR-0052)",
            "close_not_adjudicator",
        ));
    }
    let claim = state
        .work_store()
        .active_claim_for_item(&project.project_id, item_key)
        .await
        .map_err(store_error)?
        .ok_or_else(|| {
            ApiError::with_code(
                StatusCode::FORBIDDEN,
                format!("item {item_key} has no live claim — there is nothing to land"),
                "close_no_live_claim",
            )
        })?;
    // The verdict the close rides on: the CLAIM RUN's closable verdict,
    // not the caller's. One read of the field's fold.
    let verdict = state
        .stores
        .run_summaries
        .platform_records()
        .latest_verdict_of_run(fabro_types::OrchestrationField::Closable, &claim.run_id)
        .await
        .map_err(|error| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("reading the closable verdicts failed: {error}"),
            )
        })?;
    match verdict {
        Some(fabro_types::OrchestrationVerdict::Enabled) => Ok(Some(claim)),
        _ if verified_by_close_authorized_writer(state, &claim.run_id).await? => {
            // The second arm (denkhaus/work#1968): adjudicator-verified.
            tracing::info!(
                claim_run_id = %claim.run_id,
                item_key = %item_key,
                "work item close authorized by an adjudicator-verified merge verdict"
            );
            Ok(Some(claim))
        }
        verdict => Err(ApiError::with_code(
            StatusCode::FORBIDDEN,
            format!(
                "item {item_key} waits for `closable: enabled` on its run, or for a \
                 `merge: verified` verdict a work_item_close workflow wrote — the close is \
                 merge-complete or adjudicator-verified, and the claim run's latest closable \
                 verdict is {} (ADR-0039 decision 6)",
                verdict.map_or_else(
                    || "none (never adjudicated)".to_string(),
                    |verdict| verdict.to_string()
                )
            ),
            "close_not_closable",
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

/// Clear the run-id claim label after a release, best effort: the claim
/// record is already terminal; a failed projection enqueues the outbox job.
async fn best_effort_clear_claim(state: &Arc<AppState>, project: &WorkProject, claim: &WorkClaim) {
    let tracker = match state.work_tracker_for_project(project).await {
        Ok(tracker) => tracker,
        Err(error) => {
            tracing::warn!(error = %error, "tracker unavailable for claim clear");
            return;
        }
    };
    if let Err(error) = tracker
        .clear_claim(project, &claim.item_key, &claim.run_id.to_string())
        .await
    {
        tracing::warn!(
            claim_id = %claim.claim_id,
            error = %error,
            "tracker claim clear failed; queued for retry"
        );
        let _ = state
            .work_store()
            .enqueue(
                "claim.cleared",
                serde_json::json!({
                    "claim_id": claim.claim_id,
                    "project_id": claim.project_id,
                    "item_key": claim.item_key,
                    "run_id": claim.run_id.to_string(),
                }),
                &format!("claim-cleared:{}", claim.claim_id),
            )
            .await;
        return;
    }
    // The write-through door records what the forge just proved
    // (denkhaus/work#1857): the clear marker keeps the reconciler's
    // awaiting-merge arm off the forge and makes a label collection
    // due. A failed write is logged, never fatal: the transition's own
    // outbox job (enqueued with the state change) drains, clears again
    // and marks in its completion transaction.
    if let Err(error) = state
        .work_store()
        .mark_label_cleared(&claim.claim_id, chrono::Utc::now())
        .await
    {
        tracing::warn!(
            claim_id = %claim.claim_id,
            error = ?error,
            "tracker claim clear marker write failed; the outbox job marks on drain"
        );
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
    }
}

fn api_project(project: WorkProject) -> ApiWorkProject {
    ApiWorkProject {
        backpressure_open_pr_cap: project.backpressure_open_pr_cap,
        claim_comment_enabled:    project.claim_comment_enabled,
        claim_label_prefix:       project.claim_label_prefix,
        display_name:             project.display_name,
        lane_labels:              project.lane_labels.into_iter().collect(),
        project_id:               project.project_id,
        project_label:            project.project_label,
        target_repo:              project.target_repo,
        tracker_provider:         project.tracker_provider,
        tracker_repo:             project.tracker_repo,
    }
}

fn api_claim(claim: WorkClaim) -> Result<ApiWorkClaim, ApiError> {
    Ok(ApiWorkClaim {
        claim_id:       uuid::Uuid::parse_str(&claim.claim_id).map_err(|_| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "stored claim has an invalid id",
            )
        })?,
        granted_at:     claim.granted_at,
        item_key:       claim.item_key,
        lane:           claim.lane,
        pr_url:         claim.pr_url,
        project_id:     claim.project_id,
        release_reason: claim.release_reason,
        released_at:    claim.released_at,
        run_id:         claim.run_id.to_string(),
        state:          api_state(claim.state),
        updated_at:     claim.updated_at,
    })
}

fn api_event(event: WorkClaimEvent) -> ApiWorkClaimEvent {
    ApiWorkClaimEvent {
        at:         event.at,
        claim_id:   event.claim_id,
        from_state: event.from_state.map(api_state),
        reason:     event.reason,
        run_id:     event.run_id.to_string(),
        seq:        event.seq,
        to_state:   api_state(event.to_state),
    }
}

fn api_state(state: ClaimState) -> WorkClaimState {
    match state {
        ClaimState::Granted => WorkClaimState::Granted,
        ClaimState::Active => WorkClaimState::Active,
        ClaimState::AwaitingMerge => WorkClaimState::AwaitingMerge,
        ClaimState::Landed => WorkClaimState::Landed,
        ClaimState::Released => WorkClaimState::Released,
    }
}

fn store_state(state: WorkClaimState) -> ClaimState {
    match state {
        WorkClaimState::Granted => ClaimState::Granted,
        WorkClaimState::Active => ClaimState::Active,
        WorkClaimState::AwaitingMerge => ClaimState::AwaitingMerge,
        WorkClaimState::Landed => ClaimState::Landed,
        WorkClaimState::Released => ClaimState::Released,
    }
}

#[cfg(test)]
mod resolve_self_tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use axum::extract::{Path, State};
    use axum::http::{HeaderMap, StatusCode};
    use chrono::Utc;
    use fabro_api::types::WorkClaimNextRequest;
    use fabro_static::EnvVars;
    use fabro_store::platform_records::PlatformRecord;
    use fabro_types::{GitRunTarget, Principal, RunId, RunTarget, SystemActorKind, WorkflowPath};
    use fabro_work::{TrackerProvider, WorkItem, WorkItemFilter};

    use super::{
        WorkCaller, bind_claim_to_caller, bind_granted_run_id, get_gate_verdict,
        require_claim_held_by_run, resolve_caller_project, resolve_project,
    };
    use crate::principal_middleware::{
        AuthContextSlot, RequestAuth, RequestAuthContext, RequiredRunManagementActor,
    };
    use crate::server::{AppState, run_records};
    use crate::test_support::TestAppStateBuilder;
    use crate::worker_token::WorkerScopeSet;

    const MINIMAL_DOT: &str = r#"digraph Test {
        graph [goal="Test"]
        start [shape=Mdiamond]
        exit  [shape=Msquare]
        start -> exit
    }"#;

    fn state() -> Arc<AppState> {
        TestAppStateBuilder::new()
            .env_lookup(|_| None)
            .vault_entries([(EnvVars::OPENAI_API_KEY, "test-openai-api-key")])
            .build()
    }

    async fn create_run_with_target(state: &Arc<AppState>, target: RunTarget) -> RunId {
        let entrypoint = WorkflowPath::new("workflow.fabro").unwrap();
        let files = BTreeMap::from([(entrypoint.clone(), MINIMAL_DOT.to_string())]);
        let version =
            fabro_types::WorkflowVersion::new(entrypoint, files, BTreeMap::new()).unwrap();
        let version = fabro_workflow_version::ValidatedWorkflowVersion::new(version).unwrap();
        let workflow_version_id =
            fabro_workflow_version::WorkflowVersionStore::new(state.store_ref().blobs())
                .put(&version)
                .await
                .unwrap();
        let run_id = RunId::new();
        let response = Box::pin(crate::server::handler::runs::create_run_from_intent(
            Arc::clone(state),
            crate::server::handler::runs::CreateRunFromIntentRequest {
                intent:          fabro_api::types::RunIntent {
                    workflow_version_id,
                    target,
                    args: fabro_api::types::RunIntentArgs::default(),
                    environment_id: None,
                    parent_id: None,
                    title: None,
                    goal: None,
                    force: None,
                },
                explicit_run_id: Some(run_id),
                actor:           Principal::System {
                    system_kind: SystemActorKind::Engine,
                },
                headers:         HeaderMap::new(),
                automation:      None,
            },
        ))
        .await;
        assert_eq!(
            response.status(),
            StatusCode::CREATED,
            "the fixture run must be created"
        );
        run_id
    }

    fn bound_project() -> fabro_work::WorkProject {
        fabro_work::WorkProject {
            project_id:               "fabro".to_string(),
            display_name:             "Fabro".to_string(),
            tracker_provider:         "github".to_string(),
            tracker_repo:             "denkhaus/work".to_string(),
            target_repo:              Some("denkhaus/fabro".to_string()),
            project_label:            "project:fabro".to_string(),
            lane_labels:              [("loop".to_string(), "lane:loop".to_string())]
                .into_iter()
                .collect(),
            claim_label_prefix:       "fabro:run:".to_string(),
            claim_comment_enabled:    false,
            backpressure_open_pr_cap: 0,
        }
    }

    #[tokio::test]
    async fn self_resolves_to_the_project_bound_to_the_runs_target_repo() {
        let state = state();
        state
            .work_store()
            .upsert_project(&bound_project())
            .await
            .unwrap();
        let run_id = create_run_with_target(
            &state,
            RunTarget::Git(GitRunTarget {
                repo:   "denkhaus/fabro".to_string(),
                branch: "denkhaus".to_string(),
                tag:    None,
                sha:    None,
            }),
        )
        .await;
        let auth = RequiredRunManagementActor(Principal::Worker { run_id });
        let project = resolve_project(&state, &auth.0, "self").await.unwrap();
        assert_eq!(project.project_id, "fabro");
        assert_eq!(project.target_repo.as_deref(), Some("denkhaus/fabro"));
    }

    #[tokio::test]
    async fn self_with_an_unbound_target_repo_is_not_found() {
        let state = state();
        state
            .work_store()
            .upsert_project(&bound_project())
            .await
            .unwrap();
        let run_id = create_run_with_target(
            &state,
            RunTarget::Git(GitRunTarget {
                repo:   "denkhaus/other".to_string(),
                branch: "main".to_string(),
                tag:    None,
                sha:    None,
            }),
        )
        .await;
        let auth = RequiredRunManagementActor(Principal::Worker { run_id });
        let error = resolve_project(&state, &auth.0, "self")
            .await
            .expect_err("no project is bound to the run's target repo");
        assert_eq!(error.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn self_without_a_git_target_is_refused() {
        let state = state();
        let run_id = create_run_with_target(&state, RunTarget::None {}).await;
        let auth = RequiredRunManagementActor(Principal::Worker { run_id });
        let error = resolve_project(&state, &auth.0, "self")
            .await
            .expect_err("a run without a git target has no `self` project");
        assert_eq!(error.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn self_flows_through_next_and_lands_in_the_bound_projects_ledger() {
        use fabro_api::types::WorkClaimNextRequest;
        use fabro_work::TrackerProvider;

        use super::claim_next;

        let state = TestAppStateBuilder::new()
            .env_lookup(|_| None)
            .vault_entries([(EnvVars::OPENAI_API_KEY, "test-openai-api-key")])
            .work_tracker(Arc::new(OneItemTracker) as Arc<dyn TrackerProvider>)
            .build();
        state
            .work_store()
            .upsert_project(&bound_project())
            .await
            .unwrap();
        let run_id = create_run_with_target(
            &state,
            RunTarget::Git(GitRunTarget {
                repo:   "denkhaus/fabro".to_string(),
                branch: "denkhaus".to_string(),
                tag:    None,
                sha:    None,
            }),
        )
        .await;
        let auth = RequiredRunManagementActor(Principal::Worker { run_id });

        let response = claim_next(
            auth,
            plain_auth_slot(),
            State(Arc::clone(&state)),
            Path("self".to_string()),
            axum::Json(WorkClaimNextRequest {
                run_id: run_id.to_string(),
                lane:   "loop".to_string(),
            }),
        )
        .await
        .unwrap();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["outcome"], "granted", "the run claims through `self`");

        // The claim must live under the RESOLVED project, never a literal
        // `self` row (the ledger split the raw path id used to cause).
        let claims = state.work_store().active_claims("fabro").await.unwrap();
        assert_eq!(
            claims.len(),
            1,
            "the grant lands in the bound project's ledger"
        );
        assert_eq!(claims[0].item_key, "denkhaus/work#1");
        let ghost = state.work_store().active_claims("self").await.unwrap();
        assert!(
            ghost.is_empty(),
            "no claim may land under the literal `self`"
        );
    }

    /// THE LOCK DOOR AT THE POOL (denkhaus/work#1420): the lane's sole
    /// open candidate carries an operator lock — claim_next answers
    /// EMPTY, no claim row lands, and the lane label is untouched. The
    /// lane stays visible for re-routing; the lock is the only hold.
    #[tokio::test]
    async fn an_operator_locked_item_is_never_granted_by_claim_next() {
        use fabro_api::types::WorkClaimNextRequest;
        use fabro_work::TrackerProvider;

        use super::claim_next;

        let state = TestAppStateBuilder::new()
            .env_lookup(|_| None)
            .vault_entries([(EnvVars::OPENAI_API_KEY, "test-openai-api-key")])
            .work_tracker(Arc::new(OneItemTracker) as Arc<dyn TrackerProvider>)
            .build();
        state
            .work_store()
            .upsert_project(&bound_project())
            .await
            .unwrap();
        // The lock lands only on an unclaimed item — this one.
        state
            .work_store()
            .lock_item("fabro", "denkhaus/work#1")
            .await
            .unwrap();
        let run_id = create_run_with_target(
            &state,
            RunTarget::Git(GitRunTarget {
                repo:   "denkhaus/fabro".to_string(),
                branch: "denkhaus".to_string(),
                tag:    None,
                sha:    None,
            }),
        )
        .await;
        let auth = RequiredRunManagementActor(Principal::Worker { run_id });

        let response = claim_next(
            auth,
            plain_auth_slot(),
            State(Arc::clone(&state)),
            Path("fabro".to_string()),
            axum::Json(WorkClaimNextRequest {
                run_id: run_id.to_string(),
                lane:   "loop".to_string(),
            }),
        )
        .await
        .unwrap();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            body["outcome"], "empty",
            "the locked candidate is skipped, the pool is empty"
        );
        assert!(
            state
                .work_store()
                .active_claims("fabro")
                .await
                .unwrap()
                .is_empty(),
            "no claim may land for a locked item"
        );
        // The unlock restores grantability — the same run, same pool.
        assert!(
            state
                .work_store()
                .unlock_item("fabro", "denkhaus/work#1")
                .await
                .unwrap(),
            "the unlock lifts a placed lock"
        );
        let auth = RequiredRunManagementActor(Principal::Worker { run_id });
        let response = claim_next(
            auth,
            plain_auth_slot(),
            State(Arc::clone(&state)),
            Path("fabro".to_string()),
            axum::Json(WorkClaimNextRequest {
                run_id: run_id.to_string(),
                lane:   "loop".to_string(),
            }),
        )
        .await
        .unwrap();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["outcome"], "granted", "the unlocked item grants again");
    }

    /// THE CLAIM-HOLD VERDICT DOOR (denkhaus/work#1474): a live run with
    /// a granted claim refuses the gate — the run arm and the claim arm
    /// both name it, computed server-side over the ledger.
    #[tokio::test]
    async fn the_gate_verdict_door_blocks_on_live_line_work() {
        let state = state();
        state
            .work_store()
            .upsert_project(&bound_project())
            .await
            .unwrap();
        let run_id = create_run_with_target(
            &state,
            RunTarget::Git(GitRunTarget {
                repo:   "denkhaus/fabro".to_string(),
                branch: "denkhaus".to_string(),
                tag:    None,
                sha:    None,
            }),
        )
        .await;
        state
            .work_store()
            .grant(&fabro_work::GrantRequest {
                project_id: "fabro".to_string(),
                item_key: "denkhaus/work#1".to_string(),
                run_id,
                lane: "loop".to_string(),
            })
            .await
            .unwrap();
        let auth = RequiredRunManagementActor(Principal::Worker { run_id });

        let response = get_gate_verdict(
            auth,
            plain_auth_slot(),
            State(Arc::clone(&state)),
            Path("fabro".to_string()),
        )
        .await
        .unwrap();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["open"], false, "live line work refuses the gate");
        let active: Vec<String> = body["active"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["run_id"].as_str().unwrap().to_string())
            .collect();
        assert!(
            active.contains(&run_id.to_string()),
            "the run arm names the live run: {active:?}"
        );
        let blocking = body["blocking"].as_array().unwrap();
        assert_eq!(blocking.len(), 1, "the claim arm names the live claim");
        assert_eq!(blocking[0]["itemKey"], "denkhaus/work#1");
        assert_eq!(blocking[0]["runId"], run_id.to_string());
    }

    /// The idle line: no runs, no claims — the door answers open.
    #[tokio::test]
    async fn the_gate_verdict_door_opens_on_an_idle_line() {
        let state = state();
        state
            .work_store()
            .upsert_project(&bound_project())
            .await
            .unwrap();
        let auth = RequiredRunManagementActor(Principal::User(fabro_types::UserPrincipal {
            identity:    fabro_types::IdpIdentity::new("https://issuer.test", "user-1")
                .expect("issuer and subject are non-empty"),
            login:       "tester".to_string(),
            auth_method: fabro_types::AuthMethod::DevToken,
            avatar_url:  None,
        }));

        let response = get_gate_verdict(
            auth,
            plain_auth_slot(),
            State(Arc::clone(&state)),
            Path("fabro".to_string()),
        )
        .await
        .unwrap();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["open"], true, "an idle line opens the gate");
        assert_eq!(
            body["active"].as_array().unwrap().len(),
            0,
            "no active runs"
        );
        assert_eq!(
            body["blocking"].as_array().unwrap().len(),
            0,
            "no blocking claims"
        );
    }

    /// The SHELF exclusion (work#1952, retro sprint 108): an archived
    /// run is SHELVED — the archive is the outcome shelf, not a flight
    /// state. The incident's exact shape (the 2026-12-05 deploy window):
    /// a blocked park with a held claim kept the trunk gate closed; the
    /// archive shelf opens it again — the shelved run is never active,
    /// and a claim on it rides to the reconciler, never the gate.
    #[tokio::test]
    async fn the_gate_verdict_door_shelves_archived_runs() {
        let state = state();
        state
            .work_store()
            .upsert_project(&bound_project())
            .await
            .unwrap();
        let run_id = create_run_with_target(
            &state,
            RunTarget::Git(GitRunTarget {
                repo:   "denkhaus/fabro".to_string(),
                branch: "denkhaus".to_string(),
                tag:    None,
                sha:    None,
            }),
        )
        .await;
        state
            .work_store()
            .grant(&fabro_work::GrantRequest {
                project_id: "fabro".to_string(),
                item_key: "denkhaus/work#1".to_string(),
                run_id,
                lane: "loop".to_string(),
            })
            .await
            .unwrap();
        // The control: unarchived, the live claim refuses the gate.
        let response = get_gate_verdict(
            RequiredRunManagementActor(Principal::Worker { run_id }),
            plain_auth_slot(),
            State(Arc::clone(&state)),
            Path("fabro".to_string()),
        )
        .await
        .unwrap();
        let body: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body["open"], false, "the control: unarchived work refuses");

        // The shelf: the operator archives the run — the gate opens.
        run_records::append(state.as_ref(), run_id, PlatformRecord::RunArchived)
            .await
            .unwrap();
        let response = get_gate_verdict(
            RequiredRunManagementActor(Principal::Worker { run_id }),
            plain_auth_slot(),
            State(Arc::clone(&state)),
            Path("fabro".to_string()),
        )
        .await
        .unwrap();
        let body: serde_json::Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(body["open"], true, "a shelved run opens the gate");
        assert_eq!(
            body["active"].as_array().unwrap().len(),
            0,
            "an archived run is never active"
        );
        assert_eq!(
            body["blocking"].as_array().unwrap().len(),
            0,
            "a claim on a shelved run rides to the reconciler, never the gate"
        );
    }

    /// One open candidate item, static fixture — the shape the original
    /// `claim_next` grant test drives.
    struct OneItemTracker;
    #[async_trait::async_trait]
    impl TrackerProvider for OneItemTracker {
        async fn list(
            &self,
            _project: &fabro_work::WorkProject,
            _filter: WorkItemFilter,
        ) -> anyhow::Result<Vec<WorkItem>> {
            Ok(vec![WorkItem {
                item_key:   "denkhaus/work#1".to_string(),
                title:      "Item 1".to_string(),
                body:       "the spec".to_string(),
                state:      "open".to_string(),
                labels:     vec!["lane:loop".to_string()],
                priority:   1,
                url:        "https://github.com/denkhaus/work/issues/1".to_string(),
                updated_at: Some(Utc::now()),
                created_at: None,
                closed_at:  None,
            }])
        }
        async fn get(
            &self,
            _project: &fabro_work::WorkProject,
            _item_key: &str,
        ) -> anyhow::Result<Option<WorkItem>> {
            Ok(None)
        }
        async fn create(
            &self,
            _project: &fabro_work::WorkProject,
            _draft: fabro_work::WorkItemDraft,
        ) -> anyhow::Result<WorkItem> {
            anyhow::bail!("not needed")
        }
        async fn update(
            &self,
            _project: &fabro_work::WorkProject,
            _item_key: &str,
            _title: Option<&str>,
            _body: Option<&str>,
        ) -> anyhow::Result<WorkItem> {
            anyhow::bail!("not needed")
        }
        async fn close(
            &self,
            _project: &fabro_work::WorkProject,
            _item_key: &str,
            _reason: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn comment(
            &self,
            _project: &fabro_work::WorkProject,
            _item_key: &str,
            _body: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn project_claim(
            &self,
            _project: &fabro_work::WorkProject,
            _item_key: &str,
            _run_id: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn clear_claim(
            &self,
            _project: &fabro_work::WorkProject,
            _item_key: &str,
            _run_id: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }
    }

    /// One candidate item whose `updated_at` the test can move — the
    /// seam the stale-basis skip's expiry arm (work#1377) reads.
    struct MoveableItemTracker {
        updated_at: std::sync::Mutex<chrono::DateTime<Utc>>,
    }
    #[async_trait::async_trait]
    impl TrackerProvider for MoveableItemTracker {
        async fn list(
            &self,
            _project: &fabro_work::WorkProject,
            _filter: WorkItemFilter,
        ) -> anyhow::Result<Vec<WorkItem>> {
            Ok(vec![WorkItem {
                item_key:   "denkhaus/work#1".to_string(),
                title:      "Item 1".to_string(),
                body:       "the spec".to_string(),
                state:      "open".to_string(),
                labels:     vec!["lane:loop".to_string()],
                priority:   1,
                url:        "https://github.com/denkhaus/work/issues/1".to_string(),
                updated_at: Some(*self.updated_at.lock().unwrap()),
                created_at: None,
                closed_at:  None,
            }])
        }
        async fn get(
            &self,
            _project: &fabro_work::WorkProject,
            _item_key: &str,
        ) -> anyhow::Result<Option<WorkItem>> {
            Ok(None)
        }
        async fn create(
            &self,
            _project: &fabro_work::WorkProject,
            _draft: fabro_work::WorkItemDraft,
        ) -> anyhow::Result<WorkItem> {
            anyhow::bail!("not needed")
        }
        async fn update(
            &self,
            _project: &fabro_work::WorkProject,
            _item_key: &str,
            _title: Option<&str>,
            _body: Option<&str>,
        ) -> anyhow::Result<WorkItem> {
            anyhow::bail!("not needed")
        }
        async fn close(
            &self,
            _project: &fabro_work::WorkProject,
            _item_key: &str,
            _reason: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn comment(
            &self,
            _project: &fabro_work::WorkProject,
            _item_key: &str,
            _body: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn project_claim(
            &self,
            _project: &fabro_work::WorkProject,
            _item_key: &str,
            _run_id: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        async fn clear_claim(
            &self,
            _project: &fabro_work::WorkProject,
            _item_key: &str,
            _run_id: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }
    }

    async fn claim_next_for_run(
        state: &Arc<crate::server::AppState>,
        run_id: RunId,
    ) -> serde_json::Value {
        let response = super::claim_next(
            RequiredRunManagementActor(Principal::Worker { run_id }),
            plain_auth_slot(),
            State(Arc::clone(state)),
            Path("self".to_string()),
            axum::Json(WorkClaimNextRequest {
                run_id: run_id.to_string(),
                lane:   "loop".to_string(),
            }),
        )
        .await
        .unwrap();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    /// The durable stale-basis skip (denkhaus/work#1377): a released
    /// stale-basis verdict keeps the item out of the NEXT run's claim
    /// pool. The per-run released-claims skip (#1186) deliberately does
    /// not protect other runs, so without this set every
    /// landed-but-open item burned one full run per lap until the human
    /// triage closed it (observed on work#1363, 2026-11-16). The
    /// verdict expires when the item moves past it — and a misroute
    /// release never suppresses (its own test below).
    #[tokio::test]
    async fn a_stale_basis_release_keeps_the_item_out_of_the_next_runs_pool() {
        let tracker = Arc::new(MoveableItemTracker {
            updated_at: std::sync::Mutex::new(Utc::now() - chrono::Duration::hours(1)),
        });
        let bumpable = Arc::clone(&tracker);
        let state = TestAppStateBuilder::new()
            .env_lookup(|_| None)
            .vault_entries([(EnvVars::OPENAI_API_KEY, "test-openai-api-key")])
            .work_tracker(tracker as Arc<dyn TrackerProvider>)
            .build();
        state
            .work_store()
            .upsert_project(&bound_project())
            .await
            .unwrap();

        let git_target = || {
            RunTarget::Git(GitRunTarget {
                repo:   "denkhaus/fabro".to_string(),
                branch: "denkhaus".to_string(),
                tag:    None,
                sha:    None,
            })
        };

        let first_run = create_run_with_target(&state, git_target()).await;
        let first = claim_next_for_run(&state, first_run).await;
        assert_eq!(
            first["outcome"], "granted",
            "the pool grants the fresh item"
        );
        let claim_id = first["claim"]["claimId"]
            .as_str()
            .expect("the granted claim id")
            .to_string();
        // The planner's stale-basis exit: release with the verdict
        // (the planner prompt's exact words).
        state
            .work_store()
            .release(&claim_id, "stale basis")
            .await
            .unwrap();

        let second_run = create_run_with_target(&state, git_target()).await;
        let second = claim_next_for_run(&state, second_run).await;
        assert_eq!(
            second["outcome"], "empty",
            "the stale-basis verdict suppresses the item for the NEXT run (work#1377): {second}"
        );

        // The item moves past the verdict (any human or system touch
        // bumps updated_at): the pool offers it again.
        *bumpable.updated_at.lock().unwrap() = Utc::now() + chrono::Duration::hours(1);
        let third_run = create_run_with_target(&state, git_target()).await;
        let third = claim_next_for_run(&state, third_run).await;
        assert_eq!(
            third["outcome"], "granted",
            "a touch after the verdict re-offers the item: {third}"
        );
    }

    /// The misroute release is per-run scope only (#1186): it never
    /// suppresses the item for other runs — only the stale-basis
    /// verdict does (work#1377).
    #[tokio::test]
    async fn a_misroute_release_never_suppresses_the_item_for_other_runs() {
        let state = TestAppStateBuilder::new()
            .env_lookup(|_| None)
            .vault_entries([(EnvVars::OPENAI_API_KEY, "test-openai-api-key")])
            .work_tracker(Arc::new(OneItemTracker) as Arc<dyn TrackerProvider>)
            .build();
        state
            .work_store()
            .upsert_project(&bound_project())
            .await
            .unwrap();

        let git_target = || {
            RunTarget::Git(GitRunTarget {
                repo:   "denkhaus/fabro".to_string(),
                branch: "denkhaus".to_string(),
                tag:    None,
                sha:    None,
            })
        };
        let first_run = create_run_with_target(&state, git_target()).await;
        let first = claim_next_for_run(&state, first_run).await;
        assert_eq!(first["outcome"], "granted");
        let claim_id = first["claim"]["claimId"]
            .as_str()
            .expect("the granted claim id")
            .to_string();
        state
            .work_store()
            .release(&claim_id, "misroute")
            .await
            .unwrap();

        let second_run = create_run_with_target(&state, git_target()).await;
        let second = claim_next_for_run(&state, second_run).await;
        assert_eq!(
            second["outcome"], "granted",
            "a misroute release stays per-run — other runs are offered the item: {second}"
        );
    }

    /// THE HEADLINE PIN (denkhaus/work#1457, ADR-0045 P1; the production
    /// burn on denkhaus/work#1312, runs 01M7NWYS…/01M7QB9Y…): a grant
    /// attempt against a live claim held by a parked `human_needed` run
    /// is REFUSED — the pool's hold arm skips the item, the fresh lap
    /// gets nothing, and the parked run's claim stays live. A parked run
    /// is a WAITING state to the hold seam (ADR-0045): the claim yields
    /// to nothing but its operator's disposition, never to a new grant.
    #[tokio::test]
    async fn a_grant_against_a_live_claim_held_by_a_parked_run_is_refused() {
        let state = TestAppStateBuilder::new()
            .env_lookup(|_| None)
            .vault_entries([(EnvVars::OPENAI_API_KEY, "test-openai-api-key")])
            .work_tracker(Arc::new(OneItemTracker) as Arc<dyn TrackerProvider>)
            .build();
        state
            .work_store()
            .upsert_project(&bound_project())
            .await
            .unwrap();

        // Lap one: the run claims the lane's only item…
        let parked_run = create_run_with_target(
            &state,
            RunTarget::Git(GitRunTarget {
                repo:   "denkhaus/fabro".to_string(),
                branch: "denkhaus".to_string(),
                tag:    None,
                sha:    None,
            }),
        )
        .await;
        let first = claim_next_for_run(&state, parked_run).await;
        assert_eq!(first["outcome"], "granted", "lap one claims the item");
        let claim_id = first["claim"]["claimId"]
            .as_str()
            .expect("the granted claim id")
            .to_string();

        // …then parks: the decision request (status human_needed,
        // terminal today, a WAITING state to the hold seam).
        let mut projection = fabro_types::RunProjection::new(
            "parked run".to_string(),
            fabro_types::RunSpec {
                run_id:              parked_run,
                settings:            fabro_types::WorkflowSettings::default(),
                graph:               fabro_types::RunGraph::new("test"),
                graph_source:        None,
                workflow_slug:       Some("develop".to_string()),
                workflow_version_id: None,
                target:              None,
                automation:          None,
                source_directory:    None,
                labels:              std::collections::HashMap::new(),
                provenance:          fabro_types::test_support::test_run_provenance(),
                definition_blob:     None,
                spec_blob:           None,
                git:                 None,
                fork_source_ref:     None,
                admission:           fabro_types::PetriAdmission::default(),
            },
            chrono::Utc::now(),
        );
        projection.status = fabro_types::RunStatus::HumanNeeded;
        let pool = state.stores.run_summaries.pool();
        let mut tx = pool.begin().await.expect("seed tx");
        fabro_store::RunSummaryStore::write_petri_run_row_on_connection(
            &mut tx,
            &parked_run,
            &projection,
        )
        .await
        .expect("run row seed");
        let projection_json = serde_json::to_string(&projection).expect("projection json");
        sqlx::query(
            "INSERT INTO petri_projection (run_id, projection_json, fold_json, \
             positions_json, stream_seq, updated_at_ms) VALUES (?, ?, '{}', '{}', 0, 0) \
             ON CONFLICT(run_id) DO UPDATE SET projection_json = excluded.projection_json",
        )
        .bind(parked_run.to_string())
        .bind(projection_json)
        .execute(&mut *tx)
        .await
        .expect("projection row seed");
        tx.commit().await.expect("seed commit");

        // Lap two: a fresh run asks for the lane. The item's live claim
        // is held by a parked run — the grant attempt must NOT grant.
        let next_run = create_run_with_target(
            &state,
            RunTarget::Git(GitRunTarget {
                repo:   "denkhaus/fabro".to_string(),
                branch: "denkhaus".to_string(),
                tag:    None,
                sha:    None,
            }),
        )
        .await;
        let second = claim_next_for_run(&state, next_run).await;
        assert_eq!(
            second["outcome"], "empty",
            "the parked run's claim holds the item out of the pool: {second}"
        );

        // The parked run's claim is untouched — the burn's re-claim
        // stampede is structurally refused, and the operator's
        // disposition stays the only release.
        let held = state
            .work_store()
            .active_claim_for_run(&parked_run)
            .await
            .expect("claim read")
            .expect("the parked run's claim stays live");
        assert_eq!(held.claim_id, claim_id);
        assert_ne!(
            held.state,
            fabro_work::ClaimState::Released,
            "the park pin: the claim never yields to a fresh lap"
        );
    }

    async fn claim_next_ask(
        state: &Arc<crate::server::AppState>,
        principal: &Principal,
        run_id: RunId,
    ) -> serde_json::Value {
        let response = super::claim_next(
            RequiredRunManagementActor(principal.clone()),
            plain_auth_slot(),
            State(Arc::clone(state)),
            Path("self".to_string()),
            axum::Json(fabro_api::types::WorkClaimNextRequest {
                run_id: run_id.to_string(),
                lane:   "loop".to_string(),
            }),
        )
        .await
        .unwrap();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    /// The write-through doors record what the forge proved
    /// (denkhaus/work#1857): the grant door marks the projection, the
    /// clear after a release marks the clear. An unset marker would read
    /// as "never projected" and put the reconciler's sweep back on the
    /// forge.
    #[tokio::test]
    async fn the_write_through_doors_mark_the_claim_label_state() {
        let tracker = Arc::new(MoveableItemTracker {
            updated_at: std::sync::Mutex::new(Utc::now()),
        });
        let state = TestAppStateBuilder::new()
            .env_lookup(|_| None)
            .vault_entries([(EnvVars::OPENAI_API_KEY, "test-openai-api-key")])
            .work_tracker(tracker as Arc<dyn TrackerProvider>)
            .build();
        let project = bound_project();
        state.work_store().upsert_project(&project).await.unwrap();

        let run = create_run_with_target(
            &state,
            RunTarget::Git(GitRunTarget {
                repo:   "denkhaus/fabro".to_string(),
                branch: "denkhaus".to_string(),
                tag:    None,
                sha:    None,
            }),
        )
        .await;
        let granted = claim_next_for_run(&state, run).await;
        assert_eq!(granted["outcome"], "granted", "{granted}");
        let claim_id = granted["claim"]["claimId"].as_str().unwrap().to_string();

        let projected = state.work_store().claim(&claim_id).await.unwrap().unwrap();
        assert!(
            projected.label_projected_at.is_some(),
            "the grant door marked the projection it wrote through"
        );
        assert_eq!(projected.label_cleared_at, None);

        let released = state.work_store().release(&claim_id, "test").await.unwrap();
        super::best_effort_clear_claim(&state, &project, &released).await;
        let cleared = state.work_store().claim(&claim_id).await.unwrap().unwrap();
        assert!(
            cleared.label_cleared_at.is_some(),
            "the clear marked the claim"
        );
        assert_eq!(
            cleared.label_projected_at, None,
            "the markers are exclusive"
        );
    }

    #[tokio::test]
    async fn a_run_that_releases_every_lane_item_gets_an_empty_claim() {
        use chrono::Utc;
        use fabro_work::{TrackerProvider, WorkItem, WorkItemFilter};

        struct TwoItemTracker;
        fn item(key: &str, priority: i64) -> WorkItem {
            WorkItem {
                item_key: key.to_string(),
                title: format!("Item {key}"),
                body: "the spec".to_string(),
                state: "open".to_string(),
                labels: vec!["lane:loop".to_string()],
                priority,
                url: format!("https://github.com/denkhaus/work/issues/{key}"),
                updated_at: Some(Utc::now()),
                created_at: None,
                closed_at: None,
            }
        }
        #[async_trait::async_trait]
        impl TrackerProvider for TwoItemTracker {
            async fn list(
                &self,
                _project: &fabro_work::WorkProject,
                _filter: WorkItemFilter,
            ) -> anyhow::Result<Vec<WorkItem>> {
                Ok(vec![item("denkhaus/work#1", 1), item("denkhaus/work#2", 2)])
            }
            async fn get(
                &self,
                _project: &fabro_work::WorkProject,
                item_key: &str,
            ) -> anyhow::Result<Option<WorkItem>> {
                Ok(Some(item(item_key, 1)))
            }
            async fn create(
                &self,
                _project: &fabro_work::WorkProject,
                _draft: fabro_work::WorkItemDraft,
            ) -> anyhow::Result<WorkItem> {
                anyhow::bail!("not needed")
            }
            async fn update(
                &self,
                _project: &fabro_work::WorkProject,
                _item_key: &str,
                _title: Option<&str>,
                _body: Option<&str>,
            ) -> anyhow::Result<WorkItem> {
                anyhow::bail!("not needed")
            }
            async fn close(
                &self,
                _project: &fabro_work::WorkProject,
                _item_key: &str,
                _reason: &str,
            ) -> anyhow::Result<()> {
                Ok(())
            }
            async fn comment(
                &self,
                _project: &fabro_work::WorkProject,
                _item_key: &str,
                _body: &str,
            ) -> anyhow::Result<()> {
                Ok(())
            }
            async fn project_claim(
                &self,
                _project: &fabro_work::WorkProject,
                _item_key: &str,
                _run_id: &str,
            ) -> anyhow::Result<()> {
                Ok(())
            }
            async fn clear_claim(
                &self,
                _project: &fabro_work::WorkProject,
                _item_key: &str,
                _run_id: &str,
            ) -> anyhow::Result<()> {
                Ok(())
            }
        }

        let state = TestAppStateBuilder::new()
            .env_lookup(|_| None)
            .vault_entries([(EnvVars::OPENAI_API_KEY, "test-openai-api-key")])
            .work_tracker(Arc::new(TwoItemTracker) as Arc<dyn TrackerProvider>)
            .build();
        state
            .work_store()
            .upsert_project(&bound_project())
            .await
            .unwrap();
        let run_id = create_run_with_target(
            &state,
            RunTarget::Git(GitRunTarget {
                repo:   "denkhaus/fabro".to_string(),
                branch: "denkhaus".to_string(),
                tag:    None,
                sha:    None,
            }),
        )
        .await;
        // claim → release all → claim returns none, no re-grant
        // (denkhaus/work#1186): the same-run release skip is run-lifetime
        // long, so exhausting the lane ends the loop instead of cycling.
        let worker = Principal::Worker { run_id };
        let mut granted_items = Vec::new();
        for _ in 0..2 {
            let body = claim_next_ask(&state, &worker, run_id).await;
            assert_eq!(body["outcome"], "granted", "the lane still has items");
            let claim_id = body["claim"]["claimId"].as_str().unwrap().to_string();
            granted_items.push(body["item"]["itemKey"].as_str().unwrap().to_string());
            state
                .work_store()
                .release(&claim_id, "misroute")
                .await
                .unwrap();
        }
        assert_eq!(
            granted_items,
            vec!["denkhaus/work#1".to_string(), "denkhaus/work#2".to_string()],
            "the run claims each lane item exactly once"
        );
        let body = claim_next_ask(&state, &worker, run_id).await;
        assert_eq!(
            body["outcome"], "empty",
            "a run that released every open lane item gets an empty claim, no re-grant"
        );
    }

    #[tokio::test]
    async fn a_non_run_caller_cannot_use_self() {
        let state = state();
        state
            .work_store()
            .upsert_project(&bound_project())
            .await
            .unwrap();
        let auth = RequiredRunManagementActor(Principal::Webhook {
            delivery_id: "delivery".to_string(),
        });
        let error = resolve_project(&state, &auth.0, "self")
            .await
            .expect_err("`self` is reserved for run-scoped callers");
        assert_eq!(error.status(), StatusCode::BAD_REQUEST);
    }

    fn foreign_project() -> fabro_work::WorkProject {
        fabro_work::WorkProject {
            project_id:               "other".to_string(),
            display_name:             "Other".to_string(),
            tracker_provider:         "github".to_string(),
            tracker_repo:             "denkhaus/work".to_string(),
            target_repo:              Some("denkhaus/other".to_string()),
            project_label:            "project:other".to_string(),
            lane_labels:              [("loop".to_string(), "lane:loop".to_string())]
                .into_iter()
                .collect(),
            claim_label_prefix:       "fabro:run:".to_string(),
            claim_comment_enabled:    false,
            backpressure_open_pr_cap: 0,
        }
    }

    /// A run on denkhaus/fabro is scoped to project fabro: `self` and the
    /// literal id both pass, every other project — reads included — is
    /// refused with the scope in the message (denkhaus/work#991).
    #[tokio::test]
    async fn a_worker_is_bound_to_its_own_project_beyond_it_refused() {
        let state = state();
        state
            .work_store()
            .upsert_project(&bound_project())
            .await
            .unwrap();
        state
            .work_store()
            .upsert_project(&foreign_project())
            .await
            .unwrap();
        let run_id = create_run_with_target(
            &state,
            RunTarget::Git(GitRunTarget {
                repo:   "denkhaus/fabro".to_string(),
                branch: "denkhaus".to_string(),
                tag:    None,
                sha:    None,
            }),
        )
        .await;
        let auth = RequiredRunManagementActor(Principal::Worker { run_id });

        let caller = resolve_caller_project(
            &state,
            &auth,
            &worker_auth_slot(WorkerScopeSet::run_worker_with_agent_run_tools()).0,
            "self",
        )
        .await
        .unwrap();
        assert_eq!(caller.project().project_id, "fabro");
        let caller = resolve_caller_project(
            &state,
            &auth,
            &worker_auth_slot(WorkerScopeSet::run_worker_with_agent_run_tools()).0,
            "fabro",
        )
        .await
        .unwrap();
        assert_eq!(caller.project().project_id, "fabro");

        let error = resolve_caller_project(
            &state,
            &auth,
            &worker_auth_slot(WorkerScopeSet::run_worker_with_agent_run_tools()).0,
            "other",
        )
        .await
        .expect_err("a foreign project is beyond the run's scope — reads included");
        assert_eq!(error.status(), StatusCode::FORBIDDEN);
    }

    /// The request's auth slot for a worker token carrying `scopes`.
    fn worker_auth_slot(scopes: WorkerScopeSet) -> RequestAuth {
        let context = RequestAuthContext::authenticated_worker(RunId::new(), scopes);
        RequestAuth(AuthContextSlot(Arc::new(std::sync::Mutex::new(context))))
    }

    /// An empty auth slot for direct handler calls whose caller is a user
    /// (no worker scopes to read).
    fn plain_auth_slot() -> RequestAuth {
        RequestAuth(AuthContextSlot::initial())
    }

    /// A runless supervisor token (ADR-0046: the runless session's
    /// throwaway run id, supervisor scope) is served by the explicit
    /// project id — the shared resolution every work door passes through
    /// (denkhaus/work#1709).
    #[tokio::test]
    async fn a_runless_supervisor_resolves_the_explicit_project() {
        let state = state();
        state
            .work_store()
            .upsert_project(&foreign_project())
            .await
            .unwrap();
        let auth = RequiredRunManagementActor(Principal::Worker {
            run_id: RunId::new(),
        });
        let auth_slot = worker_auth_slot(WorkerScopeSet::run_worker_supervisor());

        let caller = resolve_caller_project(&state, &auth, &auth_slot.0, "other")
            .await
            .expect("the explicit project is authoritative for a runless supervisor");
        assert_eq!(caller.project().project_id, "other");

        let error = resolve_caller_project(&state, &auth, &auth_slot.0, "missing")
            .await
            .expect_err("an unknown project id stays a not-found");
        assert_eq!(error.status(), StatusCode::NOT_FOUND);
    }

    /// Without a project the runless supervisor gets the teaching error
    /// that names the fix, never the phantom run lookup
    /// (denkhaus/work#1709).
    #[tokio::test]
    async fn a_runless_supervisor_without_a_project_gets_the_teaching_error() {
        let state = state();
        let run_id = RunId::new();
        let auth = RequiredRunManagementActor(Principal::Worker { run_id });
        let auth_slot = worker_auth_slot(WorkerScopeSet::run_worker_supervisor());

        let error = resolve_caller_project(&state, &auth, &auth_slot.0, "self")
            .await
            .expect_err("`self` has no run to resolve through");
        assert_eq!(error.status(), StatusCode::BAD_REQUEST);
        let message = error.to_string();
        assert!(
            message.contains("runless session passes the project id explicitly"),
            "the error teaches the fix: {message}"
        );
        assert!(
            !message.contains("cannot resolve"),
            "no phantom run lookup: {message}"
        );
    }

    /// The supervisor capability is what earns the runless widening: a
    /// plain worker token whose run is gone resolves no project — an
    /// explicit id included (denkhaus/work#1709).
    #[tokio::test]
    async fn a_plain_worker_without_a_run_resolves_no_project() {
        let state = state();
        state
            .work_store()
            .upsert_project(&foreign_project())
            .await
            .unwrap();
        let auth = RequiredRunManagementActor(Principal::Worker {
            run_id: RunId::new(),
        });
        let auth_slot = worker_auth_slot(WorkerScopeSet::run_worker_with_agent_run_tools());

        let error = resolve_caller_project(&state, &auth, &auth_slot.0, "other")
            .await
            .expect_err("a vanished run earns no explicit-project path");
        assert_eq!(error.status(), StatusCode::BAD_REQUEST);
    }

    use tower::ServiceExt as _;
    /// One item for the list and the show reads of the runless door pin.
    struct RunlessDoorTracker;
    #[async_trait::async_trait]
    impl TrackerProvider for RunlessDoorTracker {
        async fn list(
            &self,
            _project: &fabro_work::WorkProject,
            _filter: WorkItemFilter,
        ) -> anyhow::Result<Vec<WorkItem>> {
            Ok(vec![Self::item()])
        }
        async fn get(
            &self,
            _project: &fabro_work::WorkProject,
            item_key: &str,
        ) -> anyhow::Result<Option<WorkItem>> {
            Ok((item_key == "denkhaus/work#1709").then(Self::item))
        }
        async fn create(
            &self,
            _project: &fabro_work::WorkProject,
            _draft: fabro_work::WorkItemDraft,
        ) -> anyhow::Result<WorkItem> {
            anyhow::bail!("not needed")
        }
        async fn update(
            &self,
            _project: &fabro_work::WorkProject,
            _item_key: &str,
            _title: Option<&str>,
            _body: Option<&str>,
        ) -> anyhow::Result<WorkItem> {
            anyhow::bail!("not needed")
        }
        async fn close(
            &self,
            _project: &fabro_work::WorkProject,
            _item_key: &str,
            _reason: &str,
        ) -> anyhow::Result<()> {
            anyhow::bail!("not needed")
        }
        async fn comment(
            &self,
            _project: &fabro_work::WorkProject,
            _item_key: &str,
            _body: &str,
        ) -> anyhow::Result<()> {
            anyhow::bail!("not needed")
        }
        async fn project_claim(
            &self,
            _project: &fabro_work::WorkProject,
            _item_key: &str,
            _run_id: &str,
        ) -> anyhow::Result<()> {
            anyhow::bail!("not needed")
        }
        async fn clear_claim(
            &self,
            _project: &fabro_work::WorkProject,
            _item_key: &str,
            _run_id: &str,
        ) -> anyhow::Result<()> {
            anyhow::bail!("not needed")
        }
    }

    impl RunlessDoorTracker {
        fn item() -> WorkItem {
            WorkItem {
                item_key:   "denkhaus/work#1709".to_string(),
                title:      "Runless supervisor".to_string(),
                body:       "the spec".to_string(),
                state:      "open".to_string(),
                labels:     vec!["project:fabro".to_string()],
                priority:   1,
                url:        "https://github.com/denkhaus/work/issues/1709".to_string(),
                updated_at: Some(Utc::now()),
                created_at: None,
                closed_at:  None,
            }
        }
    }

    async fn runless_supervisor_call(
        state: &Arc<AppState>,
        path_and_query: &str,
    ) -> (StatusCode, serde_json::Value) {
        let app = crate::test_support::build_test_router(Arc::clone(state));
        // The runless session's token: a throwaway run id that names no
        // run, the supervisor scope (handler/sessions.rs).
        let token = state.test_issue_worker_token_supervisor(&RunId::new());
        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .method(axum::http::Method::GET)
                    .uri(format!("/api/v1{path_and_query}"))
                    .header(axum::http::header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(axum::body::Body::empty())
                    .expect("request builds"),
            )
            .await
            .expect("request runs");
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("the body reads");
        let body = serde_json::from_slice(&body).expect("the body is JSON");
        (status, body)
    }

    /// End to end over the router: the runless supervisor token lists and
    /// shows work items with an explicit project, and the same token
    /// without one gets the teaching error (denkhaus/work#1709).
    #[tokio::test]
    async fn a_runless_supervisor_token_lists_and_shows_with_an_explicit_project() {
        let state = TestAppStateBuilder::new()
            .env_lookup(|_| None)
            .vault_entries([(EnvVars::OPENAI_API_KEY, "test-openai-api-key")])
            .work_tracker(Arc::new(RunlessDoorTracker))
            .build();
        state
            .work_store()
            .upsert_project(&bound_project())
            .await
            .unwrap();

        let (status, body) = runless_supervisor_call(
            &state,
            "/projects/fabro/work-items/item?itemKey=denkhaus%2Fwork%231709",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "the show read is served: {body}");
        assert_eq!(
            body["itemKey"], "denkhaus/work#1709",
            "the show body: {body}"
        );

        let (status, body) =
            runless_supervisor_call(&state, "/projects/fabro/work-items?limit=5").await;
        assert_eq!(status, StatusCode::OK, "the list read is served: {body}");
        assert_eq!(body["data"].as_array().expect("a list").len(), 1);

        let (status, body) =
            runless_supervisor_call(&state, "/projects/self/work-items?limit=5").await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "the teaching error: {body}"
        );
        let text = body.to_string();
        assert!(
            text.contains("runless session passes the project id explicitly"),
            "the error teaches the fix: {text}"
        );
    }

    /// A user names any project; `self` stays reserved for runs.
    #[tokio::test]
    async fn a_user_resolves_any_project() {
        let state = state();
        state
            .work_store()
            .upsert_project(&bound_project())
            .await
            .unwrap();
        state
            .work_store()
            .upsert_project(&foreign_project())
            .await
            .unwrap();
        let auth = RequiredRunManagementActor(Principal::User(fabro_types::UserPrincipal {
            identity:    fabro_types::IdpIdentity::new("https://issuer.test", "user-1")
                .expect("issuer and subject are non-empty"),
            login:       "tester".to_string(),
            auth_method: fabro_types::AuthMethod::DevToken,
            avatar_url:  None,
        }));
        let caller = resolve_caller_project(
            &state,
            &auth,
            &worker_auth_slot(WorkerScopeSet::run_worker_with_agent_run_tools()).0,
            "other",
        )
        .await
        .unwrap();
        assert_eq!(caller.project().project_id, "other");
    }

    /// Claim-owning routes bind to the run: a worker touches only claims
    /// whose run is its own; a user touches any (denkhaus/work#991).
    #[tokio::test]
    async fn a_claim_belongs_to_its_run_for_workers() {
        let state = state();
        state
            .work_store()
            .upsert_project(&bound_project())
            .await
            .unwrap();
        let holder = create_run_with_target(
            &state,
            RunTarget::Git(GitRunTarget {
                repo:   "denkhaus/fabro".to_string(),
                branch: "denkhaus".to_string(),
                tag:    None,
                sha:    None,
            }),
        )
        .await;
        let stranger = RunId::new();
        let granted = state
            .work_store()
            .grant(&fabro_work::GrantRequest {
                project_id: "fabro".to_string(),
                item_key:   "denkhaus/work#7".to_string(),
                run_id:     holder,
                lane:       "loop".to_string(),
            })
            .await
            .unwrap();
        let claim = match granted {
            fabro_work::GrantOutcome::Granted(claim) => claim,
            other => panic!("the fixture grant must succeed: {other:?}"),
        };

        bind_claim_to_caller(
            &RequiredRunManagementActor(Principal::Worker { run_id: holder }),
            &claim,
        )
        .expect("the holding run touches its own claim");
        bind_claim_to_caller(
            &RequiredRunManagementActor(Principal::User(fabro_types::UserPrincipal {
                identity:    fabro_types::IdpIdentity::new("https://issuer.test", "user-1")
                    .expect("issuer and subject are non-empty"),
                login:       "tester".to_string(),
                auth_method: fabro_types::AuthMethod::DevToken,
                avatar_url:  None,
            })),
            &claim,
        )
        .expect("a user touches any claim");

        let error = bind_claim_to_caller(
            &RequiredRunManagementActor(Principal::Worker { run_id: stranger }),
            &claim,
        )
        .expect_err("a foreign run's claim is beyond the worker's scope");
        assert_eq!(error.status(), StatusCode::FORBIDDEN);
    }

    /// grant/next pin the body runId to the authenticated run for
    /// workers: a foreign runId is refused loudly, never stamped over
    /// (denkhaus/work#991).
    #[test]
    fn grant_pins_the_body_run_id_for_workers() {
        let run_a = RunId::new();
        let run_b = RunId::new();
        let caller = WorkCaller::RunWorker {
            run_id:  run_a,
            project: bound_project(),
        };
        assert_eq!(bind_granted_run_id(&caller, run_a).unwrap(), run_a);
        let error = bind_granted_run_id(&caller, run_b)
            .expect_err("a foreign body runId is refused, not stamped over");
        assert_eq!(error.status(), StatusCode::FORBIDDEN);

        let caller = WorkCaller::User {
            project: bound_project(),
        };
        assert_eq!(
            bind_granted_run_id(&caller, run_b).unwrap(),
            run_b,
            "users keep granting for any run"
        );
    }

    /// Close and update are claim-bound for workers: the run must HOLD a
    /// live claim on the item — another run's claim and no claim at all
    /// are both beyond scope (denkhaus/work#991).
    #[tokio::test]
    async fn close_and_update_require_a_live_claim_held_by_the_run() {
        let state = state();
        state
            .work_store()
            .upsert_project(&bound_project())
            .await
            .unwrap();
        let holder = create_run_with_target(
            &state,
            RunTarget::Git(GitRunTarget {
                repo:   "denkhaus/fabro".to_string(),
                branch: "denkhaus".to_string(),
                tag:    None,
                sha:    None,
            }),
        )
        .await;
        let stranger = RunId::new();
        state
            .work_store()
            .grant(&fabro_work::GrantRequest {
                project_id: "fabro".to_string(),
                item_key:   "denkhaus/work#9".to_string(),
                run_id:     holder,
                lane:       "loop".to_string(),
            })
            .await
            .unwrap();

        let holder_caller = WorkCaller::RunWorker {
            run_id:  holder,
            project: bound_project(),
        };
        require_claim_held_by_run(&state, &holder_caller, "denkhaus/work#9")
            .await
            .expect("the holding run closes and edits its claimed item");

        let stranger_caller = WorkCaller::RunWorker {
            run_id:  stranger,
            project: bound_project(),
        };
        let error = require_claim_held_by_run(&state, &stranger_caller, "denkhaus/work#9")
            .await
            .expect_err("an item another run holds is beyond scope");
        assert_eq!(error.status(), StatusCode::FORBIDDEN);

        let error = require_claim_held_by_run(&state, &stranger_caller, "denkhaus/work#404")
            .await
            .expect_err("an unclaimed item is beyond a worker's scope too");
        assert_eq!(error.status(), StatusCode::FORBIDDEN);

        let user_caller = WorkCaller::User {
            project: bound_project(),
        };
        require_claim_held_by_run(&state, &user_caller, "denkhaus/work#9")
            .await
            .expect("a user closes and edits without holding a claim");
    }
}

#[cfg(test)]
mod view_materialization_tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use async_trait::async_trait;
    use axum::response::IntoResponse as _;
    use axum_extra::extract::Query as ExtraQuery;
    use fabro_static::EnvVars;
    use fabro_types::Principal;

    use super::{WorkItemGetQuery, get_work_item, rate_limited_detail, refresh_work_item_view};
    use crate::principal_middleware::{AuthContextSlot, RequestAuth, RequiredRunManagementActor};
    use crate::server::AppState;
    use crate::test_support::TestAppStateBuilder;

    /// An empty auth slot for direct handler calls whose caller is a user.
    fn plain_auth_slot() -> RequestAuth {
        RequestAuth(AuthContextSlot::initial())
    }

    /// The scripted forge for the seam tests: one item, a read-failure
    /// switch, a quota switch, and a mutable title — the moves the pins
    /// need.
    struct SwitchForge {
        item:             Mutex<fabro_work::WorkItem>,
        fail_reads:       AtomicBool,
        /// The quota script (denkhaus/work#1556): reads fail as the
        /// port's typed `RateLimited` class with an announced window.
        rate_limit_reads: AtomicBool,
    }

    impl SwitchForge {
        fn new() -> Self {
            Self {
                item:             Mutex::new(fabro_work::WorkItem {
                    item_key:   "denkhaus/work#1".to_string(),
                    title:      "Item as the forge serves it".to_string(),
                    body:       "the spec body".to_string(),
                    state:      "open".to_string(),
                    labels:     vec!["project:fabro".to_string()],
                    priority:   2,
                    url:        "https://github.com/denkhaus/work/issues/1".to_string(),
                    updated_at: None,
                    created_at: None,
                    closed_at:  None,
                }),
                fail_reads:       AtomicBool::new(false),
                rate_limit_reads: AtomicBool::new(false),
            }
        }

        fn fail_reads(&self) {
            self.fail_reads.store(true, Ordering::SeqCst);
        }

        fn rate_limit_reads(&self) {
            self.rate_limit_reads.store(true, Ordering::SeqCst);
        }

        /// The read failure the switches script: the typed quota class
        /// first, the plain prose failure otherwise.
        fn read_failure(&self) -> anyhow::Error {
            if self.rate_limit_reads.load(Ordering::SeqCst) {
                return anyhow::Error::new(fabro_work::TrackerError::RateLimited {
                    window: Some(Duration::from_secs(45)),
                });
            }
            anyhow::anyhow!("forge unavailable")
        }

        fn edit_title(&self, title: &str) {
            self.item.lock().expect("forge item lock").title = title.to_string();
        }
    }

    #[async_trait]
    impl fabro_work::TrackerProvider for SwitchForge {
        async fn list(
            &self,
            _project: &fabro_work::WorkProject,
            filter: fabro_work::WorkItemFilter,
        ) -> anyhow::Result<Vec<fabro_work::WorkItem>> {
            if self.fail_reads.load(Ordering::SeqCst)
                || self.rate_limit_reads.load(Ordering::SeqCst)
            {
                return Err(self.read_failure());
            }
            let item = self.item.lock().expect("forge item lock").clone();
            let state_ok = match filter.state {
                fabro_work::WorkItemStateFilter::Closed => item.state == "closed",
                fabro_work::WorkItemStateFilter::All => true,
                fabro_work::WorkItemStateFilter::Open => item.state == "open",
            };
            Ok(if state_ok { vec![item] } else { Vec::new() })
        }

        async fn get(
            &self,
            _project: &fabro_work::WorkProject,
            item_key: &str,
        ) -> anyhow::Result<Option<fabro_work::WorkItem>> {
            if self.fail_reads.load(Ordering::SeqCst)
                || self.rate_limit_reads.load(Ordering::SeqCst)
            {
                return Err(self.read_failure());
            }
            let item = self.item.lock().expect("forge item lock").clone();
            Ok((item.item_key == item_key).then_some(item))
        }

        async fn create(
            &self,
            _project: &fabro_work::WorkProject,
            _draft: fabro_work::WorkItemDraft,
        ) -> anyhow::Result<fabro_work::WorkItem> {
            anyhow::bail!("the switch forge creates nothing")
        }

        async fn update(
            &self,
            _project: &fabro_work::WorkProject,
            item_key: &str,
            title: Option<&str>,
            body: Option<&str>,
        ) -> anyhow::Result<fabro_work::WorkItem> {
            let mut item = self.item.lock().expect("forge item lock");
            anyhow::ensure!(item.item_key == item_key, "work item {item_key} not found");
            if let Some(title) = title {
                item.title = title.to_string();
            }
            if let Some(body) = body {
                item.body = body.to_string();
            }
            Ok(item.clone())
        }

        async fn close(
            &self,
            _project: &fabro_work::WorkProject,
            _item_key: &str,
            _reason: &str,
        ) -> anyhow::Result<()> {
            self.item.lock().expect("forge item lock").state = "closed".to_string();
            Ok(())
        }

        async fn comment(
            &self,
            _project: &fabro_work::WorkProject,
            _item_key: &str,
            _body: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn project_claim(
            &self,
            _project: &fabro_work::WorkProject,
            _item_key: &str,
            _run_id: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn clear_claim(
            &self,
            _project: &fabro_work::WorkProject,
            _item_key: &str,
            _run_id: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }
    }

    fn project() -> fabro_work::WorkProject {
        fabro_work::WorkProject {
            project_id:               "fabro".to_string(),
            display_name:             "Fabro".to_string(),
            tracker_provider:         "github".to_string(),
            tracker_repo:             "denkhaus/work".to_string(),
            target_repo:              None,
            project_label:            "project:fabro".to_string(),
            lane_labels:              [("loop".to_string(), "lane:loop".to_string())]
                .into_iter()
                .collect(),
            claim_label_prefix:       fabro_work::DEFAULT_CLAIM_LABEL_PREFIX.to_owned(),
            claim_comment_enabled:    false,
            backpressure_open_pr_cap: 0,
        }
    }

    fn user_auth() -> RequiredRunManagementActor {
        RequiredRunManagementActor(Principal::User(fabro_types::UserPrincipal {
            identity:    fabro_types::IdpIdentity::new("https://issuer.test", "user-1")
                .expect("issuer and subject are non-empty"),
            login:       "tester".to_string(),
            auth_method: fabro_types::AuthMethod::DevToken,
            avatar_url:  None,
        }))
    }

    async fn state_with_forge(forge: Arc<SwitchForge>) -> Arc<AppState> {
        let state = TestAppStateBuilder::new()
            .env_lookup(|_| None)
            .vault_entries([(EnvVars::OPENAI_API_KEY, "test-openai-api-key")])
            .work_tracker_through_view(forge as Arc<dyn fabro_work::TrackerProvider>)
            .build();
        state.work_store().upsert_project(&project()).await.unwrap();
        state
    }

    async fn show_item(state: &Arc<AppState>) -> serde_json::Value {
        let response = get_work_item(
            user_auth(),
            plain_auth_slot(),
            axum::extract::State(Arc::clone(state)),
            axum::extract::Path("fabro".to_string()),
            ExtraQuery(WorkItemGetQuery {
                item_key: "denkhaus/work#1".to_string(),
            }),
        )
        .await
        .expect("the work show door answers");
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        serde_json::from_slice(&body).unwrap()
    }

    /// THE EVIDENCE-CAPTURE PIN (ADR-0050, work#1557): the read door
    /// that died on 2026-11-21 — `work show` against a quota-exhausted
    /// forge — serves from the materialized view once warm. The forge
    /// sits under the adapter exactly as production seats it; the door
    /// is unchanged.
    #[tokio::test]
    async fn the_work_show_door_serves_from_the_view_when_the_forge_dies() {
        let forge = Arc::new(SwitchForge::new());
        let state = state_with_forge(Arc::clone(&forge)).await;

        let warm = show_item(&state).await;
        assert_eq!(warm["title"], "Item as the forge serves it");

        // The quota window closes; every forge read now fails.
        forge.fail_reads();

        let degraded = show_item(&state).await;
        assert_eq!(
            degraded["title"], "Item as the forge serves it",
            "a warm view never fails hard while the forge is down"
        );
    }

    /// The park-posture carrier (denkhaus/work#1556): the door's
    /// rate-limited detail is parseable by the EXISTING run-park fold —
    /// `fabro_llm::gateway::reset_window` reads a Reopens window out of
    /// it, and a window over the fold's park threshold means a gear lap
    /// whose stage records this failure parks
    /// (`Blocked { QuotaRateLimit }`, work preserved) instead of
    /// failing. The no-window answer announces nothing parkable.
    #[test]
    fn the_rate_limited_detail_carries_the_prose_the_run_park_fold_parses() {
        let long = rate_limited_detail(Some(Duration::from_hours(1)));
        let parsed = fabro_llm::gateway::reset_window(&long, std::time::SystemTime::now());
        assert!(
            matches!(
                parsed,
                Some(fabro_llm::gateway::RateLimitWindow::Reopens(wait))
                    if wait > fabro_llm::LONG_RATE_LIMIT_WINDOW
            ),
            "a window over the fold's threshold parks the lap: {parsed:?} from {long}"
        );

        let short = rate_limited_detail(Some(Duration::from_secs(45)));
        let parsed = fabro_llm::gateway::reset_window(&short, std::time::SystemTime::now());
        assert!(
            matches!(
                parsed,
                Some(fabro_llm::gateway::RateLimitWindow::Reopens(wait))
                    if wait <= fabro_llm::LONG_RATE_LIMIT_WINDOW
            ),
            "a short window stays on the fold's retry side: {parsed:?} from {short}"
        );

        let unannounced = rate_limited_detail(None);
        assert_eq!(
            fabro_llm::gateway::reset_window(&unannounced, std::time::SystemTime::now()),
            None,
            "no announced window, no park prose"
        );
    }

    /// THE QUOTA-PARK POSTURE PIN (denkhaus/work#1556): a quota-class
    /// tracker failure through a work door answers a STRUCTURED,
    /// machine-readable rate-limited error — an error CODE with the
    /// announced window in its meta, never prose. The detail carries
    /// the reset prose the existing run-park fold parses
    /// (`fabro_llm::gateway::reset_window`), so a gear lap whose stage
    /// dies on this door parks with preserved work
    /// (`Blocked { QuotaRateLimit }`) instead of hard-failing.
    #[tokio::test]
    async fn a_quota_class_tracker_failure_answers_the_structured_rate_limited_code() {
        let forge = Arc::new(SwitchForge::new());
        let state = state_with_forge(Arc::clone(&forge)).await;

        // The quota window closes BEFORE anything is cached: a cold
        // view has nothing to serve, so the failure reaches the door.
        forge.rate_limit_reads();

        let error = get_work_item(
            user_auth(),
            plain_auth_slot(),
            axum::extract::State(Arc::clone(&state)),
            axum::extract::Path("fabro".to_string()),
            ExtraQuery(WorkItemGetQuery {
                item_key: "denkhaus/work#1".to_string(),
            }),
        )
        .await
        .expect_err("the quota-class failure answers as an error");
        let response = error.into_response();
        assert_eq!(response.status(), axum::http::StatusCode::TOO_MANY_REQUESTS);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            body["errors"][0]["code"], "tracker_rate_limited",
            "the door answers a machine-readable code, not prose: {body}"
        );
        assert_eq!(
            body["errors"][0]["meta"]["window_seconds"], 45,
            "the announced window rides the wire for precise waits: {body}"
        );
        let detail = body["errors"][0]["detail"].as_str().unwrap_or_default();
        assert!(
            detail.contains("will reset at"),
            "the detail carries the reset prose the run-park fold parses: {detail}"
        );
    }

    /// The refresh door (ADR-0050): a foreign edit made directly at the
    /// forge stays invisible to reads until the explicit refresh runs;
    /// the user-only door picks it up, a worker is refused.
    #[tokio::test]
    async fn the_refresh_door_picks_up_foreign_edits() {
        let forge = Arc::new(SwitchForge::new());
        let state = state_with_forge(Arc::clone(&forge)).await;

        let stale = show_item(&state).await;
        assert_eq!(stale["title"], "Item as the forge serves it");

        forge.edit_title("Foreignly edited at the forge");
        let still_stale = show_item(&state).await;
        assert_eq!(
            still_stale["title"], "Item as the forge serves it",
            "write-invalidation only: the foreign edit is invisible"
        );

        let response = refresh_work_item_view(
            user_auth(),
            axum::extract::State(Arc::clone(&state)),
            axum::extract::Path("fabro".to_string()),
            axum::Json(fabro_api::types::WorkItemRefreshRequest {
                item_key: Some("denkhaus/work#1".to_string()),
            }),
        )
        .await
        .expect("the refresh door answers");
        assert_eq!(response.status(), axum::http::StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let report: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(report["refreshed"], 1);
        assert_eq!(report["changed"], 1);

        let refreshed = show_item(&state).await;
        assert_eq!(
            refreshed["title"], "Foreignly edited at the forge",
            "after the refresh the door serves the foreign edit"
        );

        // The door is user-only: a worker principal is refused.
        let run_id = fabro_types::RunId::new();
        let refused = refresh_work_item_view(
            RequiredRunManagementActor(Principal::Worker { run_id }),
            axum::extract::State(Arc::clone(&state)),
            axum::extract::Path("fabro".to_string()),
            axum::Json(fabro_api::types::WorkItemRefreshRequest { item_key: None }),
        )
        .await
        .expect_err("a worker may not refresh the view");
        assert_eq!(refused.status(), axum::http::StatusCode::FORBIDDEN);
    }

    /// The write-through pin at the door level: a close through the
    /// seam materializes the closed state, and the next read serves it
    /// without the forge.
    #[tokio::test]
    async fn a_close_through_the_seam_serves_closed_from_the_view() {
        let forge = Arc::new(SwitchForge::new());
        let state = state_with_forge(Arc::clone(&forge)).await;
        let _ = show_item(&state).await;

        let tracker = state.work_tracker_for_project(&project()).await.unwrap();
        tracker
            .close(&project(), "denkhaus/work#1", "landed with evidence")
            .await
            .unwrap();

        forge.fail_reads();
        let served = show_item(&state).await;
        assert_eq!(
            served["state"], "closed",
            "the closed state serves from the view while the forge is down"
        );
    }
}

/// The project delete door (denkhaus/work#1832): fail-closed on live
/// claims, and total otherwise — the record and the view go, a later read
/// answers not-found.
#[cfg(test)]
mod project_delete_tests {
    use std::sync::Arc;

    use axum::extract::{Path, State};
    use axum::http::StatusCode;
    use axum::response::IntoResponse as _;
    use fabro_static::EnvVars;
    use fabro_types::{AuthMethod, IdpIdentity, RunId, UserPrincipal};

    use super::{delete_project, retrieve_project};
    use crate::error::ApiError;
    use crate::principal_middleware::RequiredUser;
    use crate::server::AppState;
    use crate::test_support::TestAppStateBuilder;

    fn operator() -> RequiredUser {
        RequiredUser(UserPrincipal {
            identity:    IdpIdentity::new("https://issuer.test", "operator")
                .expect("issuer and subject are non-empty"),
            login:       "operator".to_string(),
            auth_method: AuthMethod::DevToken,
            avatar_url:  None,
        })
    }

    fn state() -> Arc<AppState> {
        TestAppStateBuilder::new()
            .env_lookup(|_| None)
            .vault_entries([(EnvVars::OPENAI_API_KEY, "test-openai-api-key")])
            .build()
    }

    fn project() -> fabro_work::WorkProject {
        fabro_work::WorkProject {
            project_id:               "fabro".to_string(),
            display_name:             "Fabro".to_string(),
            tracker_provider:         "github".to_string(),
            tracker_repo:             "denkhaus/work".to_string(),
            target_repo:              Some("denkhaus/fabro".to_string()),
            project_label:            "project:fabro".to_string(),
            lane_labels:              [("loop".to_string(), "lane:loop".to_string())]
                .into_iter()
                .collect(),
            claim_label_prefix:       "fabro:run:".to_string(),
            claim_comment_enabled:    false,
            backpressure_open_pr_cap: 0,
        }
    }

    async fn seed_project(state: &Arc<AppState>) {
        state.work_store().upsert_project(&project()).await.unwrap();
    }

    async fn delete(state: &Arc<AppState>, project_id: &str) -> Result<StatusCode, ApiError> {
        delete_project(
            operator(),
            State(Arc::clone(state)),
            Path(project_id.to_string()),
        )
        .await
        .map(|response| response.into_response().status())
    }

    async fn read(state: &Arc<AppState>, project_id: &str) -> Result<StatusCode, ApiError> {
        retrieve_project(
            operator(),
            State(Arc::clone(state)),
            Path(project_id.to_string()),
        )
        .await
        .map(|response| response.into_response().status())
    }

    /// A live claim refuses the deletion; the refusal names the count and
    /// the remedy, and the project stands untouched.
    #[tokio::test]
    async fn a_live_claim_refuses_the_deletion_and_teaches_the_remedy() {
        let state = state();
        seed_project(&state).await;
        let store = state.work_store();
        let granted = store
            .grant(&fabro_work::GrantRequest {
                project_id: "fabro".to_string(),
                item_key:   "denkhaus/work#1".to_string(),
                run_id:     RunId::new(),
                lane:       "loop".to_string(),
            })
            .await
            .unwrap();
        assert!(matches!(granted, fabro_work::GrantOutcome::Granted(_)));
        let terminal = match store
            .grant(&fabro_work::GrantRequest {
                project_id: "fabro".to_string(),
                item_key:   "denkhaus/work#2".to_string(),
                run_id:     RunId::new(),
                lane:       "loop".to_string(),
            })
            .await
            .unwrap()
        {
            fabro_work::GrantOutcome::Granted(claim) => claim,
            other => panic!("the fixture grant wins: {other:?}"),
        };
        store
            .release(&terminal.claim_id, "test history")
            .await
            .unwrap();

        let error = delete(&state, "fabro")
            .await
            .expect_err("a live claim refuses the deletion");

        assert_eq!(error.status(), StatusCode::CONFLICT);
        let text = error.to_string();
        assert!(
            text.contains("1 live claim"),
            "the refusal names the count: {text}"
        );
        assert!(
            text.contains("fabro work release"),
            "the refusal names the remedy: {text}"
        );
        assert_eq!(
            read(&state, "fabro").await.unwrap(),
            StatusCode::OK,
            "nothing moved"
        );
    }

    /// No live claim: the door removes the record and its view, and the
    /// next read answers not-found. A second delete answers not-found too.
    #[tokio::test]
    async fn a_project_without_live_claims_is_deleted_and_reads_not_found() {
        let state = state();
        seed_project(&state).await;
        let store = state.work_store();
        let views = fabro_work::WorkItemViewStore::new(state.db_pool.clone());
        views
            .record_universe("fabro", &["denkhaus/work#1".to_string()])
            .await
            .unwrap();
        assert!(!views.universe("fabro").await.unwrap().is_empty());
        assert_eq!(
            read(&state, "fabro").await.unwrap(),
            StatusCode::OK,
            "the fixture project reads before the delete"
        );

        assert_eq!(
            delete(&state, "fabro").await.unwrap(),
            StatusCode::NO_CONTENT
        );

        assert_eq!(
            read(&state, "fabro")
                .await
                .expect_err("the record is gone")
                .status(),
            StatusCode::NOT_FOUND
        );
        assert!(views.universe("fabro").await.unwrap().is_empty());
        assert!(store.projects().await.unwrap().is_empty());
        assert_eq!(
            delete(&state, "fabro")
                .await
                .expect_err("a second delete finds nothing")
                .status(),
            StatusCode::NOT_FOUND
        );
    }
}
