//! Fork-only pin (denkhaus/work#2072): parks never consume scheduler
//! capacity and a concluded park leaves the managed map — the capacity
//! deadlock of 2026-12-09 cannot recur.
//!
//! Production shape (2026-12-09, https://mirtuell.net): five develop laps
//! parked (`blocked(parked)`) after an executor wedge was cleared by a
//! restart; `counts_toward_scheduler_capacity` counted `Blocked` toward
//! `max_concurrent_runs` (5), so every scheduled fire queued `runnable`
//! forever while no disposition door freed the slot. Only a restart
//! re-armed the line — and the restart resumed the parks, which re-parked
//! while the cause was live (twice that day).
//!
//! The behavior lives in `server.rs` upstream-owned code; this file pins
//! it against upstream merges the way `fork_worker_exit_park_tests.rs`
//! pins the quota-park settle.

use std::collections::HashMap;

use chrono::Utc;
use fabro_types::fixtures::{RUN_1, RUN_2, RUN_3, RUN_4, RUN_5};
use fabro_types::{BlockedReason, FailureReason, RunId, RunStatus, SuccessReason};

use super::{AppState, ManagedRun, managed_run, settle_managed_map_at_worker_exit};
use crate::test_support::{
    MINIMAL_DOT, create_and_start_run, default_test_server_settings, test_app_state_with_options,
    test_app_with_scheduler,
};

/// THE CAPACITY PIN: a park holds no engine process, so it never reduces
/// available scheduler capacity — `Starting`, `Running` and `Paused` still
/// do (the acceptance bullet, stated over the five park forms the incident
/// showed).
#[test]
fn parks_never_consume_scheduler_capacity() {
    for parked in [
        RunStatus::Blocked {
            blocked_reason: BlockedReason::Parked,
        },
        RunStatus::Blocked {
            blocked_reason: BlockedReason::QuotaRateLimit,
        },
        RunStatus::Blocked {
            blocked_reason: BlockedReason::SoftStop,
        },
        RunStatus::Blocked {
            blocked_reason: BlockedReason::HumanInputRequired,
        },
    ] {
        assert!(
            !super::counts_toward_scheduler_capacity(parked),
            "a blocked run never consumes a slot: {parked:?}"
        );
    }
    for counting in [RunStatus::Starting, RunStatus::Running, RunStatus::Paused {
        prior_block: None,
    }] {
        assert!(
            super::counts_toward_scheduler_capacity(counting),
            "a live process still consumes a slot: {counting:?}"
        );
    }
    for free in [
        RunStatus::Succeeded {
            reason: SuccessReason::Completed,
        },
        RunStatus::Failed {
            reason: FailureReason::WorkflowError,
        },
    ] {
        assert!(
            !super::counts_toward_scheduler_capacity(free),
            "a terminal run never consumes a slot: {free:?}"
        );
    }
}

fn seeded_map(run_id: RunId, status: RunStatus) -> HashMap<RunId, ManagedRun> {
    let mut runs = HashMap::new();
    runs.insert(
        run_id,
        managed_run(
            String::new(),
            status,
            Utc::now(),
            std::env::temp_dir().join(run_id.to_string()),
            super::RunExecutionMode::Start,
        ),
    );
    runs
}

/// THE EVICTION PIN: when the worker has concluded and the durable
/// projection parks (or settles terminally), the managed map drops the
/// entry — the ghost-slot divergence ends, and the resume door stops
/// answering "an engine process is still running" for a process-less
/// park. A live exit keeps and updates the entry.
#[test]
fn worker_exit_settlement_evicts_concluded_runs_and_updates_live_ones() {
    let parked = RunStatus::Blocked {
        blocked_reason: BlockedReason::Parked,
    };
    assert!(
        settle_managed_map_at_worker_exit(
            &mut seeded_map(RUN_1, parked),
            RUN_1,
            parked,
            None,
            None
        ),
        "a parked worker exit evicts the managed entry"
    );

    let quota = RunStatus::Blocked {
        blocked_reason: BlockedReason::QuotaRateLimit,
    };
    assert!(
        settle_managed_map_at_worker_exit(&mut seeded_map(RUN_2, quota), RUN_2, quota, None, None),
        "a quota-parked worker exit evicts the managed entry"
    );

    let succeeded = RunStatus::Succeeded {
        reason: SuccessReason::Completed,
    };
    assert!(
        settle_managed_map_at_worker_exit(
            &mut seeded_map(RUN_3, succeeded),
            RUN_3,
            succeeded,
            None,
            None
        ),
        "a terminal worker exit evicts the managed entry"
    );

    let mut live = seeded_map(RUN_4, RunStatus::Running);
    assert!(
        !settle_managed_map_at_worker_exit(&mut live, RUN_4, RunStatus::Running, None, None),
        "a live exit keeps the managed entry"
    );
    assert!(
        live.contains_key(&RUN_4),
        "the live entry is updated, not dropped"
    );
    assert!(
        live.get(&RUN_4)
            .is_some_and(|managed| managed.worker_ref.is_none()),
        "the update path clears live worker state"
    );
}

/// LINE EVIDENCE — the 2026-12-09 deadlock shape: five undismissible parks
/// hold managed entries at `max_concurrent_runs = 5`, a scheduled fire
/// queues runnable — and the fire still starts, because the parks hold no
/// slot. Before the fix the run stayed runnable forever.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_scheduled_fire_starts_with_five_parked_runs_holding_the_line() {
    let state = test_app_state_with_options(
        default_test_server_settings(),
        fabro_config::RunLayer::default(),
        5,
    );
    let app = test_app_with_scheduler(std::sync::Arc::clone(&state));

    // Five undismissible parks: workers concluded, managed entries parked.
    for run_id in [RUN_1, RUN_2, RUN_3, RUN_4, RUN_5] {
        state.runs.lock().expect("runs lock poisoned").insert(
            run_id,
            managed_run(
                String::new(),
                RunStatus::Blocked {
                    blocked_reason: BlockedReason::Parked,
                },
                Utc::now(),
                std::env::temp_dir().join(run_id.to_string()),
                super::RunExecutionMode::Start,
            ),
        );
    }

    // The scheduled fire: a fresh run queues runnable behind the parks.
    let fired = create_and_start_run(&app, MINIMAL_DOT)
        .await
        .parse::<RunId>()
        .expect("fired run id parses");

    // The fire leaves the runnable queue: the scheduler promotes it even
    // though five parks sit in the managed map (or it concludes and the
    // exit path evicts it — either way it no longer waits for a slot).
    let started = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        loop {
            let promoted = {
                let runs = state.runs.lock().expect("runs lock poisoned");
                runs.get(&fired)
                    .is_none_or(|managed| managed.status != RunStatus::Runnable)
            };
            if promoted {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    })
    .await;
    assert!(
        started.is_ok(),
        "the scheduled fire must start with five parks holding the line"
    );

    // The parks themselves are untouched by the promotion.
    let runs = state.runs.lock().expect("runs lock poisoned");
    for run_id in [RUN_1, RUN_2, RUN_3, RUN_4, RUN_5] {
        assert!(
            runs.get(&run_id)
                .is_some_and(|managed| matches!(managed.status, RunStatus::Blocked {
                    blocked_reason: BlockedReason::Parked,
                })),
            "park {run_id} stays parked and undismissed"
        );
    }
}

/// The resume-door half of the eviction: after the worker concludes and
/// the projection parks, the managed map no longer holds a live entry —
/// so `queue_run_start` no longer answers "an engine process is still
/// running" for the process-less park and the resume is accepted (the
/// dispositions own the park, not a ghost slot).
#[tokio::test]
async fn an_evicted_park_no_longer_blocks_the_resume_door() {
    let state = crate::test_support::test_app_state_with_isolated_storage();
    let run_id = RunId::new();

    // The worker concluded while the durable projection parked.
    let parked = RunStatus::Blocked {
        blocked_reason: BlockedReason::QuotaRateLimit,
    };
    seed_parked_projection(&state, run_id, parked).await;

    // A live managed entry still standing (the pre-eviction shape) would
    // 409 the door; the settlement evicts it instead.
    let mut runs = state.runs.lock().expect("runs lock poisoned");
    runs.insert(
        run_id,
        managed_run(
            String::new(),
            RunStatus::Running,
            Utc::now(),
            std::env::temp_dir().join(run_id.to_string()),
            super::RunExecutionMode::Start,
        ),
    );
    let evicted = settle_managed_map_at_worker_exit(&mut runs, run_id, parked, None, None);
    drop(runs);
    assert!(evicted, "the concluded park leaves the managed map");

    let actor = fabro_types::Principal::System {
        system_kind: fabro_types::SystemActorKind::Engine,
    };
    super::handler::lifecycle::queue_run_start(state.as_ref(), run_id, true, actor)
        .await
        .expect("a process-less park resumes through the door");
}

/// Seed a stored projection parked at `status` with one checkpoint so the
/// resume door's projection read finds a resumable park.
async fn seed_parked_projection(state: &AppState, run_id: RunId, status: RunStatus) {
    let now = Utc::now();
    let mut projection = fabro_types::RunProjection::new(
        "parked run".to_string(),
        fabro_types::RunSpec {
            run_id,
            settings: fabro_types::WorkflowSettings::default(),
            graph: fabro_types::RunGraph::new("parked"),
            graph_source: None,
            workflow_slug: None,
            workflow_version_id: None,
            target: None,
            automation: None,
            source_directory: None,
            labels: HashMap::default(),
            provenance: fabro_types::test_support::test_run_provenance(),
            definition_blob: None,
            spec_blob: None,
            git: None,
            fork_source_ref: None,
            admission: fabro_types::PetriAdmission::default(),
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
