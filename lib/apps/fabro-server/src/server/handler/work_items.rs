//! Thin module baron for the work doors (arch gate 108,
//! denkhaus/work#1937): router wiring and re-exports only — the doors
//! live in the `work` concern modules.

use std::sync::Arc;

use axum::Router;
use axum::routing::{get, post};

use super::work::{
    block_work_item, claim_next, close_work_item, create_work_item, create_work_item_comment,
    delete_project, get_gate_verdict, get_work_item, get_work_item_radius, get_work_item_runs,
    grant_claim, lane_work_item, link_observation, list_claim_events, list_claims, list_projects,
    list_work_item_comments, list_work_item_edges, list_work_items, lock_work_item,
    priority_work_item, refresh_work_item_view, relane_work_item, release_claim, retrieve_claim,
    retrieve_project,
    retrieve_work_item, transition_claim, unblock_work_item, unlink_observation, unlock_work_item,
    update_work_item, upsert_project,
};
use crate::server::AppState;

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
            "/projects/{projectId}/work-items/priority",
            post(priority_work_item),
        )
        .route(
            "/projects/{projectId}/work-items/relane",
            post(relane_work_item),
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
            "/projects/{projectId}/work-items/block",
            post(block_work_item),
        )
        .route(
            "/projects/{projectId}/work-items/unblock",
            post(unblock_work_item),
        )
        .route(
            "/projects/{projectId}/work-items/edges",
            get(list_work_item_edges),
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
