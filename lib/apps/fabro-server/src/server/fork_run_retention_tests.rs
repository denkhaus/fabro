//! Fork-only run-hygiene supervisor tests: the sandbox-reap arm's
//! candidate selection and pass behavior over a real isolated
//! `AppState`, the removal reaper's stuck-row finish, and the
//! retirement pin for the scheduled run retention (ADR-0057:
//! denkhaus/work#1843 — no pass deletes a run because of its age).

use std::collections::HashMap;
use std::sync::Arc;

use chrono::{Duration as ChronoDuration, Utc};
use fabro_types::RunId;

use super::{fork_run_retention, *};
use crate::test_support::test_app_state_with_isolated_storage;

/// The reap arm's age floor (and the brake off: the HOST disk on a busy
/// build host would otherwise widen the window under test).
fn set_sandbox_reap(state: &AppState, floor_hours: u64) {
    let mut settings = (*state.server_settings()).clone();
    settings.server.retention.terminal_sandbox_age_hours = floor_hours;
    // The brake reads the HOST disk: on a full build host (this sandbox's
    // overlay ran 88%) it activates and widens the window below the floor,
    // breaking the "without the brake" pass tests. Hermetic fix: off.
    settings.server.retention.disk_brake_percent = 0;
    *state.server_settings.write().expect("settings lock") = Arc::new(settings);
}

/// The reap arm with a disk brake threshold: `brake_percent` low enough
/// that the REAL storage-disk usage exceeds it makes the brake active in
/// tests (the brake only reads statvfs of the storage dir).
fn set_sandbox_reap_with_brake(state: &AppState, floor_hours: u64, brake_percent: u64) {
    let mut settings = (*state.server_settings()).clone();
    settings.server.retention.terminal_sandbox_age_hours = floor_hours;
    settings.server.retention.disk_brake_percent = brake_percent;
    *state.server_settings.write().expect("settings lock") = Arc::new(settings);
}

/// Seeds a terminal run whose ULID clock is `days` days old (the age
/// filter keys on the id's embedded timestamp) and returns its id.
/// The seed with a projection mutation applied before the row is
/// written (the sandbox-reap tests attach a sandbox instance this way).
async fn seed_old_terminal_run_with<F>(state: &AppState, days: i64, mutate: F) -> RunId
where
    F: FnOnce(&mut fabro_types::RunProjection),
{
    let old = Utc::now() - ChronoDuration::days(days);
    let run_id = RunId::from(ulid::Ulid::from_parts(
        u64::try_from(old.timestamp_millis()).expect("post-1970 timestamp"),
        0,
    ));

    let mut projection = fabro_types::RunProjection::new(
        "old terminal run".to_string(),
        fabro_types::RunSpec {
            run_id,
            settings: fabro_types::WorkflowSettings::default(),
            graph: fabro_types::RunGraph::new("retention"),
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
        old,
    );
    projection.status = fabro_types::RunStatus::Succeeded {
        reason: fabro_types::SuccessReason::Completed,
    };
    // The summary's completed_at (the reap arm's clock) derives from the
    // projection's conclusion record.
    projection.conclusion = Some(fabro_types::Conclusion {
        timestamp:            old,
        status:               fabro_types::StageOutcome::Succeeded,
        timing:               fabro_types::RunTiming::default(),
        failure:              None,
        final_git_commit_sha: None,
        stages:               Vec::new(),
        usage:                None,
        diff:                 fabro_types::RunDiff::default(),
        total_retries:        0,
    });
    mutate(&mut projection);

    // The runs row (the list views) AND the petri_projection row (the
    // read `run_records::projection` does — the preserve gate's source).
    let projection_json = serde_json::to_string(&projection).expect("projection json");
    let pool = state.stores.run_summaries.pool();
    let mut tx = pool.begin().await.expect("seed tx");
    fabro_store::RunSummaryStore::write_petri_run_row_on_connection(&mut tx, &run_id, &projection)
        .await
        .expect("seed run row");
    sqlx::query(
        "INSERT INTO petri_projection (run_id, projection_json, fold_json, positions_json, \
         stream_seq, updated_at_ms) VALUES (?, ?, '{}', '{}', 0, 0) ON CONFLICT(run_id) DO \
         UPDATE SET projection_json = excluded.projection_json",
    )
    .bind(run_id.to_string())
    .bind(&projection_json)
    .execute(&mut *tx)
    .await
    .expect("seed projection row");
    tx.commit().await.expect("seed commit");

    // The plan walks the storage run dirs; a run without a scratch dir is
    // invisible to it (the full-chain test's pattern).
    let storage = fabro_config::Storage::new(state.server_storage_dir());
    let scratch_root = storage.run_scratch(&run_id).root().to_path_buf();
    tokio::fs::create_dir_all(&scratch_root)
        .await
        .expect("scratch dir");
    tokio::fs::write(scratch_root.join("marker"), b"payload")
        .await
        .expect("scratch file");
    run_id
}

/// Seeds one painpoint observation on the run and returns its stored seq.
async fn seed_observation(state: &AppState, run_id: &RunId) -> u64 {
    let stored = state
        .stores
        .run_summaries
        .platform_records()
        .append(
            run_id,
            &fabro_store::platform_records::PlatformRecord::ObservationRecorded(
                fabro_store::platform_records::ObservationRecordedRecord {
                    category:  fabro_types::ObservationCategory::Painpoint,
                    text:      "seeded observation".to_string(),
                    execution: 0,
                    firing:    1,
                },
            ),
            None,
        )
        .await
        .expect("seed observation record");
    stored.seq
}

fn seed_sandbox(projection: &mut fabro_types::RunProjection, retained: bool) {
    projection.sandbox = Some(fabro_types::RunSandbox::ready(
        fabro_types::RunSandboxPlan {
            provider: fabro_types::SandboxProviderKind::DOCKER,
            image:    None,
            snapshot: None,
        },
        fabro_types::RunSandboxInstance {
            provider:          fabro_types::SandboxProviderKind::DOCKER,
            image:             None,
            snapshot:          None,
            runtime:           fabro_types::RunSandboxRuntime {
                id:                "petri-env-test".to_string(),
                working_directory: "/workspace".to_string(),
                repo_cloned:       None,
                clone_origin_url:  None,
                clone_branch:      None,
                workspace_root:    None,
                repos_root:        None,
                primary_repo_link: None,
                primary_repo_path: None,
            },
            ready_duration_ms: None,
            retained:          Some(retained),
        },
    ));
}

//
// #1299 disk clock: the sandbox-reap arm (work#168's grilled design).
//

#[tokio::test]
async fn sandbox_reap_pass_is_a_noop_when_disabled() {
    let state = test_app_state_with_isolated_storage();
    set_sandbox_reap(&state, 0);

    let stats = fork_run_retention::reap_sandboxes_pass(&state)
        .await
        .expect("disabled arm must not fail");

    assert!(
        stats.is_none(),
        "terminal_sandbox_age_hours=0 disables the arm (and the brake with it)"
    );
}

#[tokio::test]
async fn sandbox_reap_pass_fails_open_per_run_when_the_provider_config_is_absent() {
    let state = test_app_state_with_isolated_storage();
    set_sandbox_reap(&state, 48);
    // The test state configures no docker provider: the per-run prune
    // cannot load credentials, WARNs, and the pass fails OPEN — the run
    // row, its records, and its sandbox cursor stay untouched.
    let _run_id = seed_old_terminal_run_with(&state, 15, |projection| {
        seed_sandbox(projection, true);
    })
    .await;

    let stats = fork_run_retention::reap_sandboxes_pass(&state)
        .await
        .expect("the pass itself must not fail")
        .expect("the enabled arm reports stats");

    assert_eq!(stats.candidates, 1, "the old terminal run is a candidate");
    assert_eq!(
        stats.failed, 1,
        "the absent provider config fails the run open"
    );
    assert_eq!(stats.reaped, 0);
    let after = state
        .stores
        .run_summaries
        .list_all(Utc::now())
        .await
        .expect("list after");
    assert_eq!(after.len(), 1, "the run row survives a failed reap");
}

#[tokio::test]
async fn sandbox_reap_pass_skips_young_terminal_runs_without_the_brake() {
    let state = test_app_state_with_isolated_storage();
    set_sandbox_reap(&state, 48);
    let run_id = seed_old_terminal_run_with(&state, 1, |projection| {
        seed_sandbox(projection, true);
    })
    .await;

    let stats = fork_run_retention::reap_sandboxes_pass(&state)
        .await
        .expect("the pass must not fail")
        .expect("the enabled arm reports stats");

    assert_eq!(
        stats.candidates, 0,
        "a 1h-old terminal run stays under the 48h floor"
    );
    assert_eq!(after_sandbox_retained(&state, &run_id).await, Some(true));
}

//
// work#1324: the preserve gate — `environment.lifecycle.preserve` must
// stop the reap arm, exactly as it stops `delete_run_internal`.
//

/// Flags a seeded projection's environment lifecycle preserve setting.
fn seed_preserve(projection: &mut fabro_types::RunProjection) {
    projection.spec.settings.run.environment.lifecycle.preserve = true;
}

/// A preserve-flagged terminal run past the age floor (no brake needed)
/// is a candidate but never reaped: the gate loads the projection and
/// skips it. Red-first against work#1324's direct-prune implementation:
/// that arm attempts the prune (counting `failed`, never `preserved`).
#[tokio::test]
async fn sandbox_reap_pass_preserves_a_preserve_flagged_run_past_the_floor() {
    let state = test_app_state_with_isolated_storage();
    set_sandbox_reap(&state, 48);
    let run_id = seed_old_terminal_run_with(&state, 15, |projection| {
        seed_sandbox(projection, true);
        seed_preserve(projection);
    })
    .await;

    let stats = fork_run_retention::reap_sandboxes_pass(&state)
        .await
        .expect("the pass must not fail")
        .expect("the enabled arm reports stats");

    assert_eq!(stats.candidates, 1, "the old terminal run is a candidate");
    assert_eq!(stats.preserved, 1, "the preserve gate skips the run");
    assert_eq!(stats.reaped, 0);
    assert_eq!(stats.failed, 0, "the gate short-circuits before the prune");
    assert_eq!(
        after_sandbox_retained(&state, &run_id).await,
        Some(true),
        "the preserve-flagged sandbox survives the reap pass"
    );
}

/// The same gate under an ACTIVE disk brake: the brake removes the age
/// floor for a young terminal run, and preserve still wins — the brake
/// widens the window, never the protection set.
#[tokio::test]
async fn sandbox_reap_pass_preserves_a_preserve_flagged_run_under_the_brake() {
    let state = test_app_state_with_isolated_storage();
    // 1% is below any real disk usage: the brake reads statvfs of the
    // storage dir and fires.
    set_sandbox_reap_with_brake(&state, 48, 1);
    let run_id = seed_old_terminal_run_with(&state, 1, |projection| {
        seed_sandbox(projection, true);
        seed_preserve(projection);
    })
    .await;

    let stats = fork_run_retention::reap_sandboxes_pass(&state)
        .await
        .expect("the pass must not fail")
        .expect("the enabled arm reports stats");

    assert!(stats.brake, "the 1% threshold makes the brake active");
    assert_eq!(
        stats.candidates, 1,
        "the brake widens the window past the 48h floor"
    );
    assert_eq!(stats.preserved, 1, "the preserve gate skips the run");
    assert_eq!(stats.reaped, 0);
    assert_eq!(stats.failed, 0, "the gate short-circuits before the prune");
    assert_eq!(
        after_sandbox_retained(&state, &run_id).await,
        Some(true),
        "a preserve-flagged sandbox survives the reap under the brake"
    );
}

/// The stored row's sandbox retained flag — the arm's idempotency
/// cursor.
async fn after_sandbox_retained(state: &AppState, run_id: &RunId) -> Option<bool> {
    state
        .stores
        .run_summaries
        .list_all(Utc::now())
        .await
        .expect("list")
        .iter()
        .find(|run| run.id == *run_id)
        .and_then(|run| run.sandbox.as_ref())
        .and_then(fabro_types::RunSandbox::instance)
        .and_then(|instance| instance.retained)
}

//
// Removal reaper (fabro-d616 arm b) + deletion tombstone.
//

/// Seed one run row in the given status with `last_event_at_ms` offset
/// from now, through the store's own write path (plus the one column the
/// projector derives from folded events, which seeding does not have).
async fn seed_run_row(
    state: &AppState,
    run_id: &RunId,
    status: fabro_types::RunStatus,
    last_event_offset: ChronoDuration,
) {
    let now = Utc::now();
    let mut projection = fabro_types::RunProjection::new(
        format!("{status:?} fixture"),
        fabro_types::RunSpec {
            run_id:              *run_id,
            settings:            fabro_types::WorkflowSettings::default(),
            graph:               fabro_types::RunGraph::new("reaper"),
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

    let pool = state.stores.run_summaries.pool();
    let mut tx = pool.begin().await.expect("seed tx");
    fabro_store::RunSummaryStore::write_petri_run_row_on_connection(&mut tx, run_id, &projection)
        .await
        .expect("seed run row");
    sqlx::query("UPDATE runs SET last_event_at_ms = ? WHERE id = ?")
        .bind((now + last_event_offset).timestamp_millis())
        .bind(run_id.to_string())
        .execute(&mut *tx)
        .await
        .expect("seed last_event_at_ms");
    tx.commit().await.expect("seed commit");
}

/// The incident shape: a row the delete flow left in `removing` with no
/// event for over the stuck threshold is FINISHED — row gone, scratch
/// gone — by the reaper pass (fabro-d616 arm b).
#[tokio::test]
async fn removal_reaper_finishes_stuck_removing_rows() {
    let state = test_app_state_with_isolated_storage();
    let run_id = RunId::new();
    seed_run_row(
        &state,
        &run_id,
        fabro_types::RunStatus::Removing,
        ChronoDuration::minutes(-20),
    )
    .await;

    let finished = fork_run_retention::removal_reaper_pass(&state, Utc::now())
        .await
        .expect("reaper pass must not fail");

    assert_eq!(finished, 1, "the stuck removing row is finished");
    assert!(
        !state
            .stores
            .run_summaries
            .contains(&run_id)
            .await
            .expect("contains"),
        "the run row is gone"
    );
}

/// A delete that is merely slow (row fresh in `removing`) must not be
/// reaped out from under a live deletion.
#[tokio::test]
async fn removal_reaper_leaves_fresh_removing_rows() {
    let state = test_app_state_with_isolated_storage();
    let run_id = RunId::new();
    seed_run_row(
        &state,
        &run_id,
        fabro_types::RunStatus::Removing,
        ChronoDuration::minutes(-2),
    )
    .await;

    let finished = fork_run_retention::removal_reaper_pass(&state, Utc::now())
        .await
        .expect("reaper pass must not fail");

    assert_eq!(finished, 0, "a fresh removing row is not reaped");
    assert!(
        state
            .stores
            .run_summaries
            .contains(&run_id)
            .await
            .expect("contains"),
        "the run row is still there"
    );
}

/// THE fabro-d616 tombstone pin: after a delete, a LATE projector pass
/// (the resurrection vector of the 2026-10-19 incident — rm --force
/// returned success, a straggler projection re-inserted the row as
/// status=removing, the loop lane starved 10h) cannot bring the run
/// back. The upsert refuses what the tombstone guards.
#[tokio::test]
async fn deleted_runs_cannot_be_resurrected_by_a_late_projection_pass() {
    let state = test_app_state_with_isolated_storage();
    let run_id = RunId::new();
    seed_run_row(
        &state,
        &run_id,
        fabro_types::RunStatus::Removing,
        ChronoDuration::minutes(-1),
    )
    .await;

    state
        .stores
        .runs
        .delete_run(&run_id)
        .await
        .expect("delete writes the tombstone with the row removal");
    assert!(
        !state
            .stores
            .run_summaries
            .contains(&run_id)
            .await
            .expect("contains after delete"),
        "the row is gone"
    );

    // The late projector pass: same write path the projector uses, after
    // the delete completed.
    let pool = state.stores.run_summaries.pool();
    let mut tx = pool.begin().await.expect("late projection tx");
    let mut projection = fabro_types::RunProjection::new(
        "late resurrection attempt".to_string(),
        fabro_types::RunSpec {
            run_id,
            settings: fabro_types::WorkflowSettings::default(),
            graph: fabro_types::RunGraph::new("reaper"),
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
        Utc::now(),
    );
    projection.status = fabro_types::RunStatus::Running;
    fabro_store::RunSummaryStore::write_petri_run_row_on_connection(&mut tx, &run_id, &projection)
        .await
        .expect("late projector write must succeed as SQL");
    tx.commit().await.expect("late projection commit");

    assert!(
        !state
            .stores
            .run_summaries
            .contains(&run_id)
            .await
            .expect("contains after late pass"),
        "the tombstone refused the resurrection: a deleted run stays deleted"
    );
}
// ── Sandbox-reap arm (fabro-3377): candidate selection pins ────────────

/// A minimal `Run` summary for the pure reap filter: the given status,
/// terminal `completed_hours_ago`, sandbox instance with the given
/// retention.
fn reap_test_run(
    status: fabro_types::RunStatus,
    completed_hours_ago: i64,
    retained: Option<bool>,
) -> fabro_types::Run {
    use fabro_types::{
        AskFabro, RunId, RunLifecycle, RunLinks, RunOrigin, RunSandbox, RunSandboxInstance,
        RunSandboxPlan, RunSandboxRuntime, RunTimestamps, WorkflowRef,
    };

    let now = Utc::now();
    let id = RunId::new();
    let instance = RunSandboxInstance {
        provider: fabro_types::SandboxProviderKind::DOCKER,
        image: None,
        snapshot: None,
        runtime: RunSandboxRuntime {
            id:                "petri-test-l0".to_owned(),
            working_directory: "/workspace".to_owned(),
            repo_cloned:       None,
            clone_origin_url:  None,
            clone_branch:      None,
            workspace_root:    None,
            repos_root:        None,
            primary_repo_path: None,
            primary_repo_link: None,
        },
        ready_duration_ms: None,
        retained,
    };
    fabro_types::Run {
        id,
        parent_id: None,
        children_count: 0,
        claimed_seed_id: None,
        current_work_item: None,
        current_work_item_state: None,
        observation_counts: None,
        deletable: None,
        deletion_blockers: None,
        deletion_state_stale: None,
        pull_request_creation_failed: false,
        title: "reap pin".to_owned(),
        goal: "reap pin".to_owned(),
        workflow: WorkflowRef {
            slug:       None,
            name:       Some("Pin".to_owned()),
            graph_name: None,
            node_count: 0,
            edge_count: 0,
        },
        automation: None,
        repository: None,
        created_by: fabro_types::Principal::Worker { run_id: id },
        origin: RunOrigin::default(),
        labels: HashMap::default(),
        lifecycle: RunLifecycle::new(status),
        sandbox: Some(RunSandbox::ready(
            RunSandboxPlan {
                provider: fabro_types::SandboxProviderKind::DOCKER,
                image:    None,
                snapshot: None,
            },
            instance,
        )),
        workflow_version_id: None,
        models: Vec::new(),
        source_directory: None,
        timestamps: RunTimestamps {
            created_at:    now - ChronoDuration::hours(completed_hours_ago + 1),
            started_at:    Some(now - ChronoDuration::hours(completed_hours_ago + 1)),
            last_event_at: Some(now - ChronoDuration::hours(completed_hours_ago)),
            completed_at:  Some(now - ChronoDuration::hours(completed_hours_ago)),
        },
        timing: None,
        usage: lithos_llm::types::Usage::default(),
        size: fabro_types::RunSize::default(),
        ask_fabro: AskFabro::default(),
        diff: None,
        pull_request: None,
        current_question: None,
        superseded_by: None,
        retried_from: None,
        links: RunLinks { web: None },
    }
}

use fabro_types::{BlockedReason, FailureReason, RunStatus, SuccessReason};

#[test]
fn reap_candidates_take_terminal_runs_past_the_floor() {
    let now = Utc::now();
    let runs = vec![reap_test_run(
        RunStatus::Succeeded {
            reason: SuccessReason::Completed,
        },
        72,
        Some(true),
    )];

    let candidates = fork_run_retention::reap_candidates(&runs, now, 48, false);

    assert_eq!(
        candidates.len(),
        1,
        "succeeded 72h ago with a kept sandbox reaps"
    );
}

#[test]
fn reap_candidates_exclude_human_needed_and_park_at_any_age() {
    let now = Utc::now();
    let hitl = reap_test_run(RunStatus::HumanNeeded, 200, Some(true));
    let park = reap_test_run(
        RunStatus::Blocked {
            blocked_reason: BlockedReason::QuotaRateLimit,
        },
        200,
        Some(true),
    );
    let runs = vec![hitl, park];

    let candidates = fork_run_retention::reap_candidates(&runs, now, 48, false);

    assert!(
        candidates.is_empty(),
        "HITL and resumable park are protected at any age"
    );
}

#[test]
fn reap_candidates_skip_young_terminal_without_brake_but_take_them_with_it() {
    let now = Utc::now();
    let runs = vec![reap_test_run(
        RunStatus::Failed {
            reason: FailureReason::WorkflowError,
        },
        5,
        Some(true),
    )];

    assert!(
        fork_run_retention::reap_candidates(&runs, now, 48, false).is_empty(),
        "5h terminal stays under a 48h floor without the brake"
    );
    assert_eq!(
        fork_run_retention::reap_candidates(&runs, now, 48, true).len(),
        1,
        "the brake widens the age window"
    );
}

#[test]
fn reap_candidates_brake_never_widens_protections() {
    let now = Utc::now();
    let runs = vec![reap_test_run(RunStatus::HumanNeeded, 3, Some(true))];

    assert!(
        fork_run_retention::reap_candidates(&runs, now, 48, true).is_empty(),
        "HumanNeeded stays protected under the brake"
    );
}

#[test]
fn reap_candidates_skip_already_removed_or_absent_sandboxes() {
    let now = Utc::now();
    let removed = reap_test_run(
        RunStatus::Succeeded {
            reason: SuccessReason::Completed,
        },
        72,
        Some(false),
    );
    let mut absent = reap_test_run(
        RunStatus::Succeeded {
            reason: SuccessReason::Completed,
        },
        72,
        Some(true),
    );
    absent.sandbox = None;
    let runs = vec![removed, absent];

    assert!(
        fork_run_retention::reap_candidates(&runs, now, 48, false).is_empty(),
        "no point reaping an already-removed or absent sandbox"
    );
}

#[test]
fn reap_candidates_order_oldest_terminal_first() {
    let now = Utc::now();
    let young = reap_test_run(
        RunStatus::Succeeded {
            reason: SuccessReason::Completed,
        },
        50,
        Some(true),
    );
    let old = reap_test_run(RunStatus::Dead, 300, Some(true));
    let young_id = young.id;
    let old_id = old.id;
    let runs = vec![young, old];

    let candidates = fork_run_retention::reap_candidates(&runs, now, 48, false);

    assert_eq!(candidates.len(), 2);
    assert_eq!(
        candidates[0], old_id,
        "oldest terminal transition first (young.id {young_id} vs old.id {old_id})"
    );
}

#[test]
fn reap_candidates_floor_zero_disables_the_arm() {
    let now = Utc::now();
    let runs = vec![reap_test_run(
        RunStatus::Succeeded {
            reason: SuccessReason::Completed,
        },
        500,
        Some(true),
    )];

    assert!(
        fork_run_retention::reap_candidates(&runs, now, 0, true).is_empty(),
        "floor 0 disables the reap arm including the brake"
    );
}

#[test]
fn percent_used_rounds_down_and_saturates() {
    use fork_run_retention::percent_used;

    assert_eq!(percent_used(0, 0), None, "zero total has no percent");
    assert_eq!(percent_used(100, 0), Some(100), "full disk is 100");
    assert_eq!(percent_used(100, 100), Some(0), "empty disk is 0");
    assert_eq!(percent_used(1000, 250), Some(75), "75% exact");
    assert_eq!(
        percent_used(1000, 333),
        Some(66),
        "66.7% rounds down — the brake threshold must not fire early"
    );
    assert_eq!(
        percent_used(100, 150),
        Some(0),
        "available above total (reserved blocks) saturates to 0% used"
    );
}

#[test]
fn absent_sandbox_classification_names_the_idempotent_miss() {
    // work#1326: a prune whose chain says the sandbox `was not found` is
    // the expected idempotency case — DEBUG, never an ERROR wall.
    let absent =
        anyhow::anyhow!("petri lease-ledger prune: EnvError: Sandbox \"abc\" was not found");
    assert!(
        fork_run_retention::is_absent_sandbox(&absent),
        "a sandbox-not-found chain is an idempotent miss"
    );
    let unrelated = anyhow::anyhow!("loading provider config: secret store unavailable");
    assert!(
        !fork_run_retention::is_absent_sandbox(&unrelated),
        "a config failure is a real failure, not an absent sandbox"
    );
    let run_missing = anyhow::anyhow!("run 01J was not found");
    assert!(
        !fork_run_retention::is_absent_sandbox(&run_missing),
        "a not-found that is not about a sandbox stays a failure"
    );
}

#[tokio::test]
async fn reap_pass_records_its_outcome_for_the_stats_door() {
    // work#1326 stats door: the executed pass lands in the AppState cell
    // the /system/stats handler reads — "what did the last reap free".
    let state = test_app_state_with_isolated_storage();
    set_sandbox_reap(&state, 48);
    let _run_id = seed_old_terminal_run_with(&state, 15, |projection| {
        seed_sandbox(projection, true);
    })
    .await;

    let stats = fork_run_retention::reap_sandboxes_pass(&state)
        .await
        .expect("the pass itself must not fail")
        .expect("the enabled arm reports stats");
    assert_eq!(stats.failed, 1, "fixture: the provider config is absent");

    let last = state
        .last_reap_pass
        .read()
        .expect("stats cell")
        .clone()
        .expect("the executed pass is recorded");
    assert_eq!(last.reaped, stats.reaped);
    assert_eq!(last.absent, stats.absent);
    assert_eq!(last.failed, stats.failed);
    assert_eq!(last.brake, stats.brake);
    assert!(last.freed_bytes == 0, "nothing reaped freed nothing");
    assert!(
        last.disk_used_percent.is_some(),
        "statvfs on the temp storage"
    );
}

//
// ADR-0057 (denkhaus/work#1843): run retention is an operator action.
// The scheduled pass retired with its configuration key; no code path
// deletes a run because of its age. The retirement pin: an OLD archived
// run whose records are all settled — exactly what the retired pass
// deleted — survives every supervisor pass.
//

#[tokio::test]
async fn no_scheduled_pass_deletes_a_run_because_of_its_age() {
    let state = test_app_state_with_isolated_storage();
    let old = seed_old_terminal_run_with(&state, 400, |projection| {
        projection.archived_at = Some(Utc::now());
    })
    .await;
    state
        .work_store()
        .upsert_project(&fabro_work::WorkProject {
            project_id:               "fabro".to_owned(),
            display_name:             "Fabro".to_owned(),
            tracker_provider:         "github".to_owned(),
            tracker_repo:             "denkhaus/work".to_owned(),
            target_repo:              None,
            project_label:            "project:fabro".to_owned(),
            lane_labels:              std::collections::BTreeMap::new(),
            claim_label_prefix:       "fabro:run:".to_owned(),
            claim_comment_enabled:    false,
            backpressure_open_pr_cap: 0,
        })
        .await
        .expect("seed project");
    let seq = seed_observation(&state, &old).await;
    state
        .stores
        .work_item_views
        .put("fabro", &fabro_work::WorkItem {
            item_key:   "denkhaus/work#1".to_owned(),
            title:      "closed item".to_owned(),
            body:       String::new(),
            state:      "closed".to_owned(),
            labels:     Vec::new(),
            priority:   0,
            url:        "https://github.com/denkhaus/work/issues/1".to_owned(),
            updated_at: None,
            created_at: None,
            closed_at:  Some(Utc::now()),
        })
        .await
        .expect("seed item view");
    state
        .work_store()
        .link_observation("fabro", "denkhaus/work#1", &old, seq)
        .await
        .expect("seed link");
    state
        .stores
        .run_summaries
        .platform_records()
        .materialize_observation_triage(
            &old,
            seq,
            fabro_store::platform_records::ObservationState::Closed,
        )
        .await
        .expect("materialize closed");

    // Every supervisor arm runs once; none of them is an age pass.
    let reaper = fork_run_retention::removal_reaper_pass(&state, Utc::now())
        .await
        .expect("the reaper pass runs");
    assert_eq!(reaper, 0, "nothing is stuck in removing");
    let _ = fork_run_retention::reap_sandboxes_pass(&state)
        .await
        .expect("the sandbox reap runs");
    // And the manual prune asks the door: an old run is in the plan, the
    // door decides, not the age.
    let request = fabro_api::types::PruneRunsRequest {
        before:        None,
        dry_run:       false,
        labels:        HashMap::new(),
        older_than:    Some("1d".to_string()),
        orphans:       false,
        workflow:      None,
        archived_only: true,
    };
    let plan = handler::system::plan_prune(&state, &request)
        .await
        .expect("the prune plan builds");
    assert!(
        plan.run_ids.contains(&old),
        "the manual prune may plan the old run: {:?}",
        plan.run_ids
    );
    let after = state
        .stores
        .run_summaries
        .list_all(Utc::now())
        .await
        .expect("list after");
    assert_eq!(after.len(), 1, "no supervisor pass deleted the run");
    assert_eq!(after[0].id, old);
}

#[test]
fn alarm_due_fires_only_when_the_brake_path_passes_the_threshold() {
    // work#2044: the silence alarm — disk pressure with nothing reapable
    // must be loud, and the brake-off arm must stay quiet.
    assert!(
        fork_run_retention::alarm_due(Some(85), 85),
        "at the threshold the alarm fires"
    );
    assert!(
        fork_run_retention::alarm_due(Some(100), 85),
        "above the threshold the alarm fires"
    );
    assert!(
        !fork_run_retention::alarm_due(Some(84), 85),
        "below the threshold the pass stays quiet"
    );
    assert!(
        !fork_run_retention::alarm_due(None, 85),
        "a failed statvfs is reported separately, not by the alarm"
    );
    assert!(
        !fork_run_retention::alarm_due(Some(100), 0),
        "brake off (threshold 0) never alarms"
    );
}
