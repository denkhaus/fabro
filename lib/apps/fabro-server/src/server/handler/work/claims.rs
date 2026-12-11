//! The claim-ledger doors (arch gate 108, denkhaus/work#1937): the
//! server-owned claim mutex — list, grant, next, retrieve, transition,
//! release, events, and the push gate's verdict door.

use std::collections::HashMap;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use chrono::Utc;
use fabro_api::types::{
    GateActiveRun, GateVerdictResponse, WorkClaim as ApiWorkClaim,
    WorkClaimEvent as ApiWorkClaimEvent, WorkClaimEventListResponse, WorkClaimGrantOutcome,
    WorkClaimGrantRequest, WorkClaimGrantResponse, WorkClaimListResponse, WorkClaimNextOutcome,
    WorkClaimNextRequest, WorkClaimNextResponse, WorkClaimReleaseRequest, WorkClaimState,
    WorkClaimTransitionRequest,
};
use fabro_store::platform_records::{PlatformRecord, WorkClaimedRecord, WorkReleasedRecord};
use fabro_store::{RunSummaryListQuery, RunSummaryVisibility};
use fabro_types::{RunId, SortDirection};
use fabro_work::{
    ClaimState, GrantOutcome, GrantRequest, TrackerProvider, WorkClaim, WorkClaimEvent, WorkItem,
    WorkItemFilter, WorkProject,
};

use super::super::super::{acceptance, run_records, work_reconciler};
use super::{
    api_item, bind_claim_to_caller, bind_granted_run_id, not_found, resolve_caller_project,
    store_error, tracker_failed, tracker_for,
};
use crate::error::ApiError;
use crate::principal_middleware::{RequestAuth, RequiredRunManagementActor};
use crate::server::{AppState, work_claim_pool};

pub(in crate::server::handler) async fn list_claims(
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
pub(in crate::server::handler) async fn get_gate_verdict(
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

pub(in crate::server::handler) async fn grant_claim(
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
    // Dependency-edge door (denkhaus/work#1682): an item with an OPEN
    // blocker is not grantable — the pool skips it and this door
    // refuses it, the same two nets the operator lock runs (the store's
    // `grant` cannot refuse here: item state lives in the tracker, not
    // the store — so this door reads it, live, for the closed-item
    // refusal below). The refusal mirrors the lock's posture: the holding
    // run's own repeat stays `AlreadyHeld`, never a refusal — an edge
    // landing mid-run changes nothing for the run that holds the item.
    let held_by_run = state
        .work_store()
        .active_claim_for_item(&project.project_id, &request.item_key)
        .await
        .map_err(store_error)?
        .is_some_and(|claim| claim.run_id == run_id);
    if !held_by_run {
        // The blocker read degrades with its own posture (an unreadable
        // blocker stays inert): a project with no resolvable tracker
        // enforces no edges AT THIS DOOR — the claim pool (which needs
        // the tracker for its listing anyway) is the mandated
        // enforcement, and the store's grant uniqueness is the
        // unchanged net. A fixture-less test app grants as it always
        // did.
        if let Ok(tracker) = tracker_for(&state, project).await {
            // The closed-item door (denkhaus/work#2153): the item's own
            // state, read LIVE — the listing that named the item may be
            // a view row a foreign close left saying open.
            refuse_closed_item(&tracker, project, &request.item_key).await?;
            let blockers = open_blockers(&state, project, &tracker, &request.item_key).await?;
            if !blockers.is_empty() {
                let listing = blockers
                    .iter()
                    .map(|item| format!("{} ({})", item.item_key, item.title))
                    .collect::<Vec<_>>()
                    .join("; ");
                tracing::warn!(
                    item_key = %request.item_key,
                    open_blockers = blockers.len(),
                    "grant refused: the item is blocked by an open item (work#1682)"
                );
                return Err(ApiError::with_code(
                    StatusCode::CONFLICT,
                    format!(
                        "item {} is blocked by {} open item(s) (work#1682): {listing}. The item \
                         becomes grantable when every blocker closes, or when the edge is lifted \
                         with the unblock door",
                        request.item_key,
                        blockers.len()
                    ),
                    "claim_blocked_by_open",
                ));
            }
        }
    }
    // The prior-claim chain lock (denkhaus/work#2100, ADR-0039 round-1
    // decision 5 — the lock span is claim to merge-complete): an item
    // whose prior claim released while its run's pull request still
    // awaits the merge verdict is not grantable — a direct grant (the
    // `fabro_work_next` item-key path bypasses the picker) would
    // re-implement work that is waiting to land. The claim pool's
    // prior-claim arm is the first net; this door's refusal is the
    // second, the same two-net posture the blocker door runs.
    if let Some(prior) = awaiting_prior_claim(&state, &project.project_id, &request.item_key)
        .await
        .map_err(store_error)?
    {
        tracing::warn!(
            item_key = %request.item_key,
            prior_run = %prior.run_id,
            prior_claim = %prior.claim_id,
            "grant refused: the prior claim run awaits the merge verdict (work#2100)"
        );
        return Err(ApiError::with_code(
            StatusCode::CONFLICT,
            format!(
                "item {} is held by prior claim run {} whose pull request awaits the merge \
                 verdict (work#2100, ADR-0039 decision 5): no second claim while adjudication \
                 and merge are pending. The item returns to the pool when the adjudicator \
                 refuses the run or the merge lands.",
                request.item_key, prior.run_id
            ),
            "claim_prior_awaits_verdict",
        ));
    }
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

pub(in crate::server::handler) async fn retrieve_claim(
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

pub(in crate::server::handler) async fn transition_claim(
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

pub(in crate::server::handler) async fn release_claim(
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

pub(in crate::server::handler) async fn list_claim_events(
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

fn validate_claim_id(claim_id: &str) -> Result<(), ApiError> {
    uuid::Uuid::parse_str(claim_id)
        .map(|_| ())
        .map_err(|_| ApiError::bad_request("claimId must be a UUID"))
}

pub(in crate::server::handler) async fn claim_next(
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

    // Dependency-edge door (denkhaus/work#1682): an item with an OPEN
    // blocker is not grantable — the edge is the native Blocked-By
    // mechanism, and the blocker's landing (its close) is what opens
    // the item again. The same pool layer as the lock above; the grant
    // door's own refusal is the second net. A closed blocker is inert,
    // so the open-ness is resolved per blocker through the tracker and
    // cached for the walk (one read per distinct blocker per pool pass).
    let edge_blockers: HashMap<String, Vec<String>> = {
        let mut map: HashMap<String, Vec<String>> = HashMap::new();
        for edge in state
            .work_store()
            .edges(&project.project_id)
            .await
            .map_err(store_error)?
        {
            map.entry(edge.blocked_key)
                .or_default()
                .push(edge.blocking_key);
        }
        map
    };
    let mut blocker_open: HashMap<String, bool> = HashMap::new();

    // Lane backpressure (fabro-4580, ADR-0032; denkhaus/work#2123): a
    // pending merge no longer freezes the lane. When the lane's
    // `awaiting_merge` claims exceed the project's open-PR cap, the
    // grant path does NOT answer blocked up front — it falls through to
    // the pool walk below, so one pending merge cannot hold every free
    // lower-priority item hostage (the 2026-12-10 incidents: whole-lane
    // blocks while verdicts were merely pending). The over-cap state
    // resurfaces only when the walk grants nothing — the lane is truly
    // drained — as the Blocked answer at the end of this handler.
    let lane_claims = state
        .work_store()
        .active_claims_of_lane(&project.project_id, &request.lane)
        .await
        .map_err(store_error)?;
    let awaiting_merge = lane_claims
        .iter()
        .filter(|claim| claim.state == ClaimState::AwaitingMerge)
        .count();
    let backpressure_block =
        if awaiting_merge > usize::try_from(project.backpressure_open_pr_cap.max(0)).unwrap_or(0) {
            lane_claims
                .into_iter()
                .find(|claim| claim.state == ClaimState::AwaitingMerge)
        } else {
            None
        };

    for item in items {
        if locked_items.contains(&item.item_key) {
            tracing::debug!(
                item_key = %item.item_key,
                "work pool: candidate item carries an operator lock; skipped (work#1420)"
            );
            continue;
        }
        if let Some(blockers) = edge_blockers.get(&item.item_key) {
            let mut blocked = false;
            for blocker in blockers {
                let open = if let Some(open) = blocker_open.get(blocker) {
                    *open
                } else {
                    let open = tracker
                        .get(project, blocker)
                        .await
                        .ok()
                        .flatten()
                        .is_some_and(|item| item.state == "open");
                    blocker_open.insert(blocker.clone(), open);
                    open
                };
                if open {
                    blocked = true;
                    break;
                }
            }
            if blocked {
                tracing::debug!(
                    item_key = %item.item_key,
                    "work pool: candidate item is blocked by an open item; skipped (work#1682)"
                );
                continue;
            }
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
        // The prior-claim chain lock (denkhaus/work#2100, ADR-0039
        // round-1 decision 5 — the lock span is claim to
        // merge-complete): a candidate with no live claim whose latest
        // prior claim released while its run's pull request still
        // awaits the merge verdict stays out of the pool — a fresh
        // grant would re-implement work that is waiting to land (the
        // 2026-12-09 incident: a terminal run's open PR, verdict
        // pending for 6h, and the next lap re-claimed the item). Live
        // claims are the hold arm above; a read failure holds the item
        // (fail closed, the hold arm's unreadable-projection posture).
        if !live_claims.contains_key(&item.item_key) {
            match awaiting_prior_claim(&state, &project.project_id, &item.item_key).await {
                Ok(Some(prior)) => {
                    tracing::debug!(
                        item_key = %item.item_key,
                        prior_run = %prior.run_id,
                        prior_claim = %prior.claim_id,
                        "work pool: prior claim run awaits the merge verdict; skipped (work#2100)"
                    );
                    continue;
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(
                        item_key = %item.item_key,
                        error = ?error,
                        "work pool: prior claim history read failed; holding the item"
                    );
                    continue;
                }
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
        // The closed-item net (denkhaus/work#2153): the pool walks the
        // materialized view, which moves only on fabro's own writes —
        // a foreign close (a pull request's close keyword) leaves the
        // row saying open, and the pool handed denkhaus/work#2023 to a
        // develop lap 21 hours after its close. So the state is
        // re-read LIVE before the grant. The port has no batched read;
        // this sits behind every cheap skip and the walk returns at the
        // first grant, so a granting pass costs ONE tracker call (the
        // price of a batched listing), a stale row costs one call ONCE
        // (the live read moves the view row to closed, and the item
        // leaves the open listing), and a pass that grants nothing
        // costs none. A failed read propagates with its classification
        // (one call, then the caller waits out the announced window).
        let item = match tracker.get_live(project, &item.item_key).await {
            // The live answer is the fresher item: hand it to the run.
            Ok(Some(live)) if live.state != "closed" => live,
            Ok(Some(_)) => {
                tracing::warn!(
                    item_key = %item.item_key,
                    "work pool: the view lists a closed item as open; skipped and re-materialized \
                     (work#2153)"
                );
                continue;
            }
            // Absent at the tracker: not a state — the view's item
            // stands, the projection fails loudly on it.
            Ok(None) => item,
            Err(error) => return Err(tracker_failed(error)),
        };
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
                    outcome:  WorkClaimNextOutcome::Granted,
                    claim:    Some(api_claim(claim)?),
                    item:     Some(api_item(item)),
                    pr_state: None,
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
                    outcome:  WorkClaimNextOutcome::AlreadyHeld,
                    claim:    Some(api_claim(claim)?),
                    item:     held_item.map(api_item),
                    pr_state: None,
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
            outcome:  WorkClaimNextOutcome::AlreadyHeld,
            claim:    Some(api_claim(claim)?),
            item:     held_item.map(api_item),
            pr_state: None,
        })
        .into_response());
    }

    // The drained-lane arm of lane backpressure (denkhaus/work#2123): the
    // pool walk granted nothing while the lane holds an `awaiting_merge`
    // claim over cap — the lane is drained behind a pending merge verdict,
    // not misrouted or empty. The Blocked answer is the declared park
    // route: it names the blocking claim and its observed PR merge state
    // so the caller parks this lap instead of burning claim laps against
    // a verdict the merger resolves anyway. The deploy-lag signal
    // (denkhaus/work#2082) rides the same answer: a blocking claim whose
    // PR is already RECORDED merged names a serving stack lagging the
    // repo's land arm, not work in flight — the caller routes or parks.
    // No projection reads no claim: the state stays absent (unobserved).
    if let Some(blocking) = backpressure_block {
        tracing::debug!(
            claim_id = %blocking.claim_id,
            item_key = %blocking.item_key,
            run_id = %blocking.run_id,
            lane = %request.lane,
            "work pool: lane drained behind a pending merge verdict; answering blocked (work#2123)"
        );
        let blocking_pr_state = acceptance::claim_pr_state(&state, &blocking).await;
        let blocking_item = tracker
            .get(project, &blocking.item_key)
            .await
            .ok()
            .flatten();
        return Ok(Json(WorkClaimNextResponse {
            outcome:  WorkClaimNextOutcome::Blocked,
            claim:    Some(api_claim(blocking)?),
            item:     blocking_item.map(api_item),
            pr_state: blocking_pr_state,
        })
        .into_response());
    }

    Ok(Json(WorkClaimNextResponse {
        outcome:  WorkClaimNextOutcome::Empty,
        claim:    None,
        item:     None,
        pr_state: None,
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
    let Some(projection) = run_records::projection(state, claim.run_id)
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
    let verdict = work_reconciler::merge_verdict_of_run(state, claim.run_id).await;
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

/// The grant door's closed-item refusal (denkhaus/work#2153): the item's
/// state re-read LIVE at the tracker — the listing a caller picked the
/// key from may be a view row a foreign close (a pull request's close
/// keyword) left saying `open`, 21 hours after the tracker closed it.
/// A closed item answers 409 `claim_item_closed`, the blocker and
/// prior-claim refusals' posture. An item the tracker no longer has is
/// not refused here (absence is not a state; the projection fails
/// loudly on it). A failed read propagates with its classification —
/// a quota window answers `tracker_rate_limited`, never a grant made
/// blind.
async fn refuse_closed_item(
    tracker: &Arc<dyn TrackerProvider>,
    project: &WorkProject,
    item_key: &str,
) -> Result<(), ApiError> {
    match tracker.get_live(project, item_key).await {
        Ok(Some(item)) if item.state == "closed" => {
            tracing::warn!(
                item_key = %item_key,
                "grant refused: the item is closed at the tracker (work#2153)"
            );
            Err(ApiError::with_code(
                StatusCode::CONFLICT,
                format!(
                    "item {item_key} is closed at the tracker (work#2153): a closed item is no \
                     lap's work. Pick an open item, or refresh the work-item view when the \
                     listing still shows it open."
                ),
                "claim_item_closed",
            ))
        }
        Ok(_) => Ok(()),
        Err(error) => Err(tracker_failed(error)),
    }
}

/// The prior-claim chain lock's row resolver (denkhaus/work#2100, ADR-0039
/// round-1 decision 5): the item's LATEST claim, when it RELEASED while its
/// run's pull request still awaits the merge verdict — the prior claim
/// [`fabro_work::prior_claim_awaits_verdict`] names. Returns the awaiting
/// prior claim (for the refusal's message), or `None` when the item is
/// free. A live latest claim is the hold arm's own case and a landed one
/// is the closing pass's input — neither awaits. Inputs are local rows
/// (the claim history, the run's verdict, the PR projection), never the
/// tracker.
async fn awaiting_prior_claim(
    state: &AppState,
    project_id: &str,
    item_key: &str,
) -> Result<Option<WorkClaim>, fabro_work::Error> {
    let mut history = state
        .work_store()
        .claims_for_item(project_id, item_key)
        .await?;
    // `claims_for_item` is oldest-first: the latest claim is the item's
    // current chain position.
    let Some(prior) = history.pop() else {
        return Ok(None);
    };
    let verdict = work_reconciler::merge_verdict_of_run(state, prior.run_id).await;
    let pr_state = acceptance::claim_pr_state(state, &prior).await;
    Ok(fabro_work::prior_claim_awaits_verdict(&prior, verdict, pr_state).then_some(prior))
}

/// Append a work record to the run's stream, best effort: the claim in the
/// store is the authority; the record is audit. A failed append is logged,
/// never fatal to the claim path.
async fn append_work_record(state: &Arc<AppState>, run_id: RunId, record: PlatformRecord) {
    if let Err(error) = run_records::append(state, run_id, record).await {
        tracing::warn!(run_id = %run_id, error = %error, "work record append failed");
    }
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

/// Clear the run-id claim label after a release, best effort: the claim
/// record is already terminal; a failed projection enqueues the outbox job.
pub(super) async fn best_effort_clear_claim(
    state: &Arc<AppState>,
    project: &WorkProject,
    claim: &WorkClaim,
) {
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

/// The OPEN blockers of one item (work#1682): every edge naming the
/// item as `blocked_key` whose blocking item is currently open. A
/// blocker the tracker cannot answer stays inert (the degrade posture
/// the radius readers carry) — a failed read is a warning, never a
/// refusal.
pub(super) async fn open_blockers(
    state: &Arc<AppState>,
    project: &WorkProject,
    tracker: &Arc<dyn TrackerProvider>,
    item_key: &str,
) -> Result<Vec<WorkItem>, ApiError> {
    let edges = state
        .work_store()
        .edges(&project.project_id)
        .await
        .map_err(store_error)?;
    let mut blocker_keys = edges
        .into_iter()
        .filter(|edge| edge.blocked_key == item_key)
        .map(|edge| edge.blocking_key)
        .collect::<Vec<_>>();
    blocker_keys.sort_unstable();
    blocker_keys.dedup();
    let mut open = Vec::new();
    for key in blocker_keys {
        match tracker.get(project, &key).await {
            Ok(Some(item)) if item.state == "open" => open.push(item),
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(
                    blocker = %key,
                    error = ?error,
                    "blocker read failed; an unreadable blocker stays inert, never a refusal"
                );
            }
        }
    }
    Ok(open)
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

    use super::super::{
        WorkCaller, bind_claim_to_caller, bind_granted_run_id, require_claim_held_by_run,
        resolve_caller_project, resolve_project,
    };
    use super::get_gate_verdict;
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

    /// The forge behind the materializing adapter (denkhaus/work#2153):
    /// its listing keeps answering the item OPEN (the walk that seeds the
    /// view), while the state a single-item read serves is the test's
    /// knob — a foreign close the view cannot see. Counts its reads.
    struct ForeignCloseForge {
        served_state: std::sync::Mutex<&'static str>,
        gets:         std::sync::atomic::AtomicUsize,
    }

    impl ForeignCloseForge {
        fn new(served_state: &'static str) -> Arc<Self> {
            Arc::new(Self {
                served_state: std::sync::Mutex::new(served_state),
                gets:         std::sync::atomic::AtomicUsize::new(0),
            })
        }

        fn item(state: &str) -> WorkItem {
            WorkItem {
                item_key:   "denkhaus/work#2023".to_string(),
                title:      "A landed item".to_string(),
                body:       "the spec".to_string(),
                state:      state.to_string(),
                labels:     vec!["project:fabro".to_string(), "lane:loop".to_string()],
                priority:   1,
                url:        "https://github.com/denkhaus/work/issues/2023".to_string(),
                updated_at: Some(Utc::now()),
                created_at: None,
                closed_at:  None,
            }
        }

        fn gets(self: &Arc<Self>) -> usize {
            self.gets.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl TrackerProvider for ForeignCloseForge {
        async fn list(
            &self,
            _project: &fabro_work::WorkProject,
            _filter: WorkItemFilter,
        ) -> anyhow::Result<Vec<WorkItem>> {
            Ok(vec![Self::item("open")])
        }
        async fn get(
            &self,
            _project: &fabro_work::WorkProject,
            _item_key: &str,
        ) -> anyhow::Result<Option<WorkItem>> {
            self.gets.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let state = *self.served_state.lock().unwrap();
            Ok(Some(Self::item(state)))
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

    /// The state behind the production composition (denkhaus/work#2153):
    /// the scripted forge seated UNDER the materializing adapter, so the
    /// pool walks the view and the live read reaches the forge.
    async fn state_with_view_over(forge: Arc<dyn TrackerProvider>) -> Arc<AppState> {
        let state = TestAppStateBuilder::new()
            .env_lookup(|_| None)
            .vault_entries([(EnvVars::OPENAI_API_KEY, "test-openai-api-key")])
            .work_tracker_through_view(forge)
            .build();
        state
            .work_store()
            .upsert_project(&bound_project())
            .await
            .unwrap();
        state
    }

    fn git_target() -> RunTarget {
        RunTarget::Git(GitRunTarget {
            repo:   "denkhaus/fabro".to_string(),
            branch: "denkhaus".to_string(),
            tag:    None,
            sha:    None,
        })
    }

    /// THE CLOSED-ITEM NET AT THE POOL (denkhaus/work#2153): the view
    /// row says OPEN, the tracker says CLOSED — claim_next neither
    /// grants the item nor lands a claim, the view row is healed to the
    /// tracker's answer, and the whole pass cost ONE tracker read.
    #[tokio::test]
    async fn a_view_row_the_tracker_closed_is_never_granted_by_claim_next() {
        let forge = ForeignCloseForge::new("closed");
        let state = state_with_view_over(forge.clone() as Arc<dyn TrackerProvider>).await;
        let run_id = create_run_with_target(&state, git_target()).await;

        let first = claim_next_for_run(&state, run_id).await;
        assert_eq!(
            first["outcome"], "empty",
            "the closed item is skipped: nothing is granted, nothing is parked on: {first}"
        );
        assert!(
            state
                .work_store()
                .active_claims("fabro")
                .await
                .unwrap()
                .is_empty(),
            "no claim may land on a closed item"
        );
        assert_eq!(forge.gets(), 1, "the pass cost exactly one live read");
        let row = state
            .stores
            .work_item_views
            .get("fabro", "denkhaus/work#2023")
            .await
            .unwrap()
            .expect("the view holds the item");
        assert_eq!(
            row.item.state, "closed",
            "the live read moved the view row to the tracker's answer"
        );

        // The next pass walks the healed view: the item left the open
        // listing, so it costs nothing more.
        let second_run = create_run_with_target(&state, git_target()).await;
        let second = claim_next_for_run(&state, second_run).await;
        assert_eq!(
            second["outcome"], "empty",
            "the healed row stays out: {second}"
        );
        assert_eq!(forge.gets(), 1, "a healed row costs no further read");
    }

    /// The control arm of the closed-item net (denkhaus/work#2153):
    /// the same composition grants when the tracker confirms the item
    /// OPEN — the live read guards, it never blocks — and the granted
    /// item is the tracker's answer.
    #[tokio::test]
    async fn a_view_row_the_tracker_confirms_open_still_grants() {
        let forge = ForeignCloseForge::new("open");
        let state = state_with_view_over(forge.clone() as Arc<dyn TrackerProvider>).await;
        let run_id = create_run_with_target(&state, git_target()).await;

        let granted = claim_next_for_run(&state, run_id).await;
        assert_eq!(
            granted["outcome"], "granted",
            "a confirmed-open item grants: {granted}"
        );
        assert_eq!(
            granted["item"]["itemKey"], "denkhaus/work#2023",
            "the granted item rides along"
        );
        // Two forge reads, both accounted for: the live one before the
        // grant, and the claim projection's own post-claim refresh.
        assert_eq!(
            forge.gets(),
            2,
            "one live read beside the projection's refresh"
        );
    }

    /// THE CLOSED-ITEM DOOR AT THE DIRECT GRANT (denkhaus/work#2153): the
    /// `item_key` path bypasses the picker, so the door re-reads the
    /// item live itself — a closed item answers 409 `claim_item_closed`,
    /// the blocker and prior-claim refusals' posture, and no claim row
    /// lands.
    #[tokio::test]
    async fn the_grant_door_refuses_an_item_the_tracker_closed() {
        use fabro_api::types::WorkClaimGrantRequest;

        let forge = ForeignCloseForge::new("closed");
        let state = state_with_view_over(forge as Arc<dyn TrackerProvider>).await;
        let run_id = create_run_with_target(&state, git_target()).await;

        let error = super::grant_claim(
            RequiredRunManagementActor(Principal::Worker { run_id }),
            plain_auth_slot(),
            State(Arc::clone(&state)),
            Path("self".to_string()),
            axum::Json(WorkClaimGrantRequest {
                run_id:   run_id.to_string(),
                item_key: "denkhaus/work#2023".to_string(),
                lane:     "loop".to_string(),
            }),
        )
        .await
        .expect_err("a closed item is not grantable");
        assert_eq!(
            error.status(),
            StatusCode::CONFLICT,
            "the closed-item refusal is a conflict, the blocker door's own posture"
        );
        assert_eq!(
            error.code(),
            Some("claim_item_closed"),
            "the refusal carries its typed code"
        );
        assert!(
            error.detail().contains("work#2153"),
            "the refusal names the door: {}",
            error.detail()
        );
        assert!(
            state
                .work_store()
                .active_claim_for_run(&run_id)
                .await
                .unwrap()
                .is_none(),
            "the refused grant leaves no claim behind"
        );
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

    /// Seed the run's stored petri projection with a pull request link the
    /// platform observed MERGED — the shape `claim_pr_state` folds (no run
    /// row: the projection table is the read the signal makes).
    async fn seed_merged_pr_projection(state: &Arc<crate::server::AppState>, run_id: RunId) {
        let mut projection = fabro_types::RunProjection::new(
            "backpressure fixture".to_string(),
            fabro_types::RunSpec {
                run_id,
                settings: fabro_types::WorkflowSettings::default(),
                graph: fabro_types::RunGraph::new("test"),
                graph_source: None,
                workflow_slug: Some("develop".to_string()),
                workflow_version_id: None,
                target: None,
                automation: None,
                source_directory: None,
                labels: std::collections::HashMap::new(),
                provenance: fabro_types::test_support::test_run_provenance(),
                definition_blob: None,
                spec_blob: None,
                git: None,
                fork_source_ref: None,
                admission: fabro_types::PetriAdmission::default(),
            },
            chrono::Utc::now(),
        );
        projection.pull_request = Some(fabro_types::PullRequestLink {
            owner:            "denkhaus".to_string(),
            repo:             "fabro".to_string(),
            number:           898,
            state:            Some(fabro_types::PullRequestState::Merged),
            merge_commit_sha: None,
        });
        let projection_json = serde_json::to_string(&projection).unwrap();
        let pool = state.stores.run_summaries.pool();
        sqlx::query(
            "INSERT INTO petri_projection (run_id, projection_json, fold_json, \
             positions_json, stream_seq, updated_at_ms) VALUES (?, ?, '{}', '{}', 0, 0) \
             ON CONFLICT(run_id) DO UPDATE SET projection_json = excluded.projection_json",
        )
        .bind(run_id.to_string())
        .bind(projection_json)
        .execute(&pool)
        .await
        .unwrap();
    }

    /// The deploy-lag signal (denkhaus/work#2082): a lane backpressure
    /// block names the blocking claim's run and, once the platform
    /// observed the blocking pull request merged, the merged state — the
    /// 2026-12-09 wedge's blocking claim sat in awaiting_merge for ~20
    /// minutes while its PR was already merged, and the planner had no
    /// way to see it, so it spun laps.
    #[tokio::test]
    async fn a_backpressure_block_names_a_merged_blocking_pr() {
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
        let pr_url = "https://github.com/denkhaus/fabro/pull/898";
        state
            .work_store()
            .await_merge(&claim_id, pr_url)
            .await
            .unwrap();

        // Before any observed merge, the block carries the claim (with its
        // run) and no PR state — unobserved is not merged.
        let second_run = create_run_with_target(&state, git_target()).await;
        let blocked = claim_next_for_run(&state, second_run).await;
        assert_eq!(blocked["outcome"], "blocked");
        assert_eq!(
            blocked["claim"]["runId"],
            first_run.to_string(),
            "the block names the blocking claim's run: {blocked}"
        );
        assert_eq!(
            blocked["prState"],
            serde_json::Value::Null,
            "no observed state yet: {blocked}"
        );

        // The projection records the merge: the block says so.
        seed_merged_pr_projection(&state, first_run).await;
        let blocked_again = claim_next_for_run(&state, second_run).await;
        assert_eq!(blocked_again["outcome"], "blocked");
        assert_eq!(
            blocked_again["prState"], "merged",
            "the deploy-lag signal names the merged state: {blocked_again}"
        );
        assert_eq!(
            blocked_again["claim"]["prUrl"], pr_url,
            "the blocking claim still carries its pull request: {blocked_again}"
        );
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

    /// THE CHAIN-LOCK PIN (denkhaus/work#2100, ADR-0039 round-1
    /// decision 5 — the lock span is claim to merge-complete): a prior
    /// claim that RELEASED while its run's pull request still awaits
    /// the merge verdict keeps the item out of the NEXT run's pool.
    /// The prior run's claim row carries the PR link — the incident's
    /// shape (the reconciler's pre-verdict release of a run whose PR
    /// the platform never folded into a verdict: the store's unique
    /// index cannot refuse, the prior claim is terminal). MUTATION
    /// PROOF: remove the pool's prior-claim arm and this test fails
    /// with outcome `granted` on the second lap.
    #[tokio::test]
    async fn a_released_prior_claim_with_an_open_pr_blocks_the_next_grant() {
        use fabro_store::platform_records::RunOrchestrationRecord;
        use fabro_types::{OrchestrationField, OrchestrationVerdict};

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

        // Lap one: the run claims the lane's only item, opens its PR,
        // then ends pre-verdict — the claim row carries the PR link and
        // the reconciler's pre-verdict release frees the ledger row.
        let first_run = create_run_with_target(&state, git_target()).await;
        let first = claim_next_for_run(&state, first_run).await;
        assert_eq!(first["outcome"], "granted", "lap one claims the item");
        let claim_id = first["claim"]["claimId"]
            .as_str()
            .expect("the granted claim id")
            .to_string();
        state
            .work_store()
            .await_merge(&claim_id, "https://github.com/denkhaus/fabro/pull/901")
            .await
            .unwrap();
        state
            .work_store()
            .release(&claim_id, "run failed pre-verdict")
            .await
            .unwrap();

        // Lap two: a fresh run asks for the lane. The prior claim's
        // open PR with a pending merge verdict holds the item out of
        // the pool (work#2100) — no re-implementation of work that is
        // waiting to land.
        let second_run = create_run_with_target(&state, git_target()).await;
        let second = claim_next_for_run(&state, second_run).await;
        assert_eq!(
            second["outcome"], "empty",
            "the prior claim run awaits the merge verdict: {second}"
        );

        // The lock is verdict-driven, never a blanket suppression: the
        // adjudicator's refusal frees the chain and the next lap
        // claims.
        state
            .stores
            .run_summaries
            .platform_records()
            .append(
                &first_run,
                &PlatformRecord::RunOrchestration(RunOrchestrationRecord {
                    field:   OrchestrationField::Merge,
                    verdict: OrchestrationVerdict::Refused,
                    by_run:  None,
                }),
                None,
            )
            .await
            .unwrap();
        let third_run = create_run_with_target(&state, git_target()).await;
        let third = claim_next_for_run(&state, third_run).await;
        assert_eq!(
            third["outcome"], "granted",
            "the refused verdict releases the chain lock: {third}"
        );
    }

    /// The direct grant door refuses the same chain lock (work#2100):
    /// the item-key grant path (`fabro_work_next` with an explicit key)
    /// bypasses the picker, so the door itself must refuse — the same
    /// two-net posture the blocker door runs (work#1682).
    #[tokio::test]
    async fn the_grant_door_refuses_an_item_whose_prior_claim_awaits_the_verdict() {
        use fabro_api::types::WorkClaimGrantRequest;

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

        // The prior lap: claim, open the PR, release pre-verdict.
        let first_run = create_run_with_target(&state, git_target()).await;
        let first = claim_next_for_run(&state, first_run).await;
        assert_eq!(first["outcome"], "granted", "lap one claims the item");
        let claim_id = first["claim"]["claimId"]
            .as_str()
            .expect("the granted claim id")
            .to_string();
        state
            .work_store()
            .await_merge(&claim_id, "https://github.com/denkhaus/fabro/pull/901")
            .await
            .unwrap();
        state
            .work_store()
            .release(&claim_id, "run failed pre-verdict")
            .await
            .unwrap();

        // A fresh run asks the DIRECT grant door for the same item: the
        // refusal names the chain lock (409, work#2100).
        let next_run = create_run_with_target(&state, git_target()).await;
        let error = super::grant_claim(
            RequiredRunManagementActor(Principal::Worker { run_id: next_run }),
            plain_auth_slot(),
            State(Arc::clone(&state)),
            Path("self".to_string()),
            axum::Json(WorkClaimGrantRequest {
                run_id:   next_run.to_string(),
                item_key: "denkhaus/work#1".to_string(),
                lane:     "loop".to_string(),
            }),
        )
        .await
        .expect_err("the prior claim run awaits the merge verdict");
        assert_eq!(
            error.status(),
            StatusCode::CONFLICT,
            "the chain lock is a conflict, the blocker door's own posture"
        );
        assert!(
            error.detail().contains("work#2100"),
            "the refusal names the chain lock: {}",
            error.detail()
        );
        // No claim row landed for the refused run.
        assert!(
            state
                .work_store()
                .active_claim_for_run(&next_run)
                .await
                .unwrap()
                .is_none(),
            "the refused grant leaves no claim behind"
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
