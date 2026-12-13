//! The closure radius, comments, and observation-link doors (arch gate
//! 108, denkhaus/work#1937): ADR-0038's radius read, the comment verbs,
//! and the link/unlink surface.

use std::collections::HashMap;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use fabro_api::types::{
    WorkItem as ApiWorkItem, WorkItemCommentCreateRequest, WorkItemCommentList,
    WorkItemRadiusResponse, WorkObservationLinkOutcome, WorkObservationLinkRequest,
    WorkObservationLinkResponse, WorkObservationUnlinkResponse,
};
use fabro_store::platform_records::{PlatformRecord, PlatformRecordKind};
use fabro_types::RunId;
use fabro_work::WorkProject;

use super::{
    api_item, refuse_worker, resolve_caller_project, resolve_caller_project_for_principal,
    resolve_project, store_error, tracker_failed, tracker_for,
};
use crate::error::ApiError;
use crate::principal_middleware::{
    RequestAuth, RequiredRunManagementActor, RequiredSupervisorActor,
};
use crate::server::AppState;

/// The closure radius as its own read (ADR-0039 stage D): the SAME
/// computation the close gate enforces, served for the adjudicator's
/// fast path (the trivial case demands an empty radius) and the
/// operator. One implementation, two readers.
pub(in crate::server::handler) async fn get_work_item_radius(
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
        item:            api_item(item),
        radius:          radius.blocking,
        residual_radius: radius.residual,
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
pub(in crate::server::handler) async fn list_work_item_comments(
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
pub(in crate::server::handler) async fn create_work_item_comment(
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
/// body reaches the tracker without the block. The run re-lane door
/// (items.rs) stamps its audit comment with the same block.
pub(super) fn provenance_marked_body(body: &str, principal: &fabro_types::Principal) -> String {
    let actor = match principal {
        fabro_types::Principal::User(user) => format!("fabro user {}", user.login),
        fabro_types::Principal::Worker { run_id } => {
            format!("fabro supervisor, worker run {run_id}")
        }
        _ => "fabro".to_string(),
    };
    format!("{body}\n\n---\nvia {actor}")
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
pub(super) struct ClosureRadius {
    /// Open linked items that refuse the close (ADR-0038's gate).
    pub(super) blocking: Vec<ApiWorkItem>,
    /// Open linked items linked only through painpoint observations —
    /// soft pointers the close rides over with a note (work#1434).
    pub(super) residual: Vec<ApiWorkItem>,
}

pub(super) async fn closure_radius(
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
pub(in crate::server::handler) async fn link_observation(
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
        super::super::observation_triage::rederive_and_materialize(&state, &run_id, seq).await;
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
pub(in crate::server::handler) async fn unlink_observation(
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
        super::super::observation_triage::rederive_and_materialize(
            &state,
            &run_id,
            u64::from(request.seq),
        )
        .await;
    }
    Ok(Json(WorkObservationUnlinkResponse { removed }).into_response())
}

fn parse_link_run_id(run_id: &str) -> Result<RunId, ApiError> {
    run_id.parse::<RunId>().map_err(|err| {
        ApiError::bad_request(format!("invalid runId for the observation link: {err}"))
    })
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
