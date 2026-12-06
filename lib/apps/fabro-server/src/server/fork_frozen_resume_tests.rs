//! Fork-only pin (denkhaus/work#1194): the start/resume door refuses to
//! point the engine at a run the platform froze.
//!
//! Production shape (2026-11-08, runs 01M6X3WCQ…/01M6X5KAH…/01M6X7A8BM…):
//! three develop runs stood parked `human_needed`, something resumed them
//! through `POST /runs/{id}/start {resume:true}`, the engine continued for
//! 44 more minutes, and the workers' terminal `run.lifecycle succeeded`
//! landed on streams whose summary the fold keeps frozen at the park —
//! stream and summary disagreed, run_publish never fired, and the claims
//! stayed granted. FREEZE IS TRUTH: the park is absolute; continuing a
//! frozen run needs an explicit disposition (retry, rewind, owner park),
//! which all go through their own doors.

use std::collections::HashMap;

use axum::http::StatusCode;
use chrono::Utc;
use fabro_types::{Principal, RunId, RunStatus, SuccessReason, SystemActorKind};

use super::handler::lifecycle::queue_run_start;
use crate::test_support::test_app_state_with_isolated_storage;

/// Seed a stored projection frozen at `status`, with one checkpoint so a
/// resume passes the checkpoint gate and reaches the freeze check.
async fn seed_frozen_run(state: &super::AppState, run_id: &RunId, status: RunStatus) {
    let now = Utc::now();
    let mut projection = fabro_types::RunProjection::new(
        "frozen run".to_string(),
        fabro_types::RunSpec {
            run_id:              *run_id,
            settings:            fabro_types::WorkflowSettings::default(),
            graph:               fabro_types::RunGraph::new("frozen"),
            graph_source:        None,
            workflow_slug:       None,
            workflow_version_id: None,
            target:              None,
            automation:          None,
            source_directory:    None,
            labels:              HashMap::default(),
            provenance:          fabro_types::test_support::test_run_provenance(),
            definition_blob:     None,
            spec_blob:           None,
            git:                 None,
            fork_source_ref:     None,
            admission:           fabro_types::PetriAdmission::default(),
        },
        now,
    );
    projection.status = status;
    projection.checkpoints.push(fabro_types::CheckpointRecord {
        seq:        1,
        checkpoint: fabro_types::Checkpoint {
            timestamp:      now,
            current_node:   "review".to_string(),
            git_commit_sha: Some("abc123".to_string()),
        },
        diff:       fabro_types::RunDiff::default(),
    });

    let pool = state.stores.run_summaries.pool();
    let mut tx = pool.begin().await.expect("seed tx");
    let projection_json = serde_json::to_string(&projection).expect("projection json");
    sqlx::query(
        "INSERT INTO petri_projection (run_id, projection_json, fold_json, \
         positions_json, stream_seq, updated_at_ms) VALUES (?, ?, '{}', '{}', 0, 0) \
         ON CONFLICT(run_id) DO UPDATE SET projection_json = \
         excluded.projection_json",
    )
    .bind(run_id.to_string())
    .bind(projection_json)
    .execute(&mut *tx)
    .await
    .expect("projection row seed");
    tx.commit().await.expect("seed commit");
}

/// THE ENGINE-STOP PIN (denkhaus/work#1194): a resume of a frozen run is
/// refused at the door — the engine must not continue a run the platform
/// froze. The explicit dispositions (retry, rewind, owner park) are the
/// way out, each through its own door.
#[tokio::test]
async fn a_resume_of_a_frozen_run_is_refused() {
    let state = test_app_state_with_isolated_storage();
    let parked = RunId::new();
    seed_frozen_run(&state, &parked, RunStatus::HumanNeeded).await;
    let succeeded = RunId::new();
    seed_frozen_run(&state, &succeeded, RunStatus::Succeeded {
        reason: SuccessReason::Completed,
    })
    .await;

    let actor = Principal::System {
        system_kind: SystemActorKind::Engine,
    };
    for (run_id, status) in [(&parked, "human_needed"), (&succeeded, "succeeded")] {
        let error = queue_run_start(state.as_ref(), *run_id, true, actor.clone())
            .await
            .expect_err("a frozen run must not resume");
        assert_eq!(
            error.status(),
            StatusCode::CONFLICT,
            "the frozen run ({status}) is refused at the door"
        );
    }
}

/// A run in flight still resumes: the freeze never touches the restart
/// recovery the in-flight statuses own.
#[tokio::test]
async fn a_resume_of_a_run_in_flight_is_still_accepted() {
    let state = test_app_state_with_isolated_storage();
    let run_id = RunId::new();
    seed_frozen_run(&state, &run_id, RunStatus::Blocked {
        blocked_reason: fabro_types::BlockedReason::QuotaRateLimit,
    })
    .await;

    let actor = Principal::System {
        system_kind: SystemActorKind::Engine,
    };
    queue_run_start(state.as_ref(), run_id, true, actor)
        .await
        .expect("a resumable park still resumes");
}
