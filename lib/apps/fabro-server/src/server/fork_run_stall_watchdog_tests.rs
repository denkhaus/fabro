//! Fork-only run-stall watchdog tests (fabro-d4f2): the crossing-window
//! selection — a `running` run warns once as its silence passes the
//! 90-minute threshold; recent runs, terminal runs and already-crossed
//! runs do not warn again.

use std::collections::HashMap;
use std::sync::{Arc as StdArc, Mutex as StdMutex};

use chrono::{Duration as ChronoDuration, Utc};
use fabro_types::RunId;
use tracing::field::{Field, Visit};
use tracing::{Event as TracingEvent, Subscriber};
use tracing_subscriber::layer::Context as SubscriberContext;
use tracing_subscriber::prelude::*;
use tracing_subscriber::{Layer, Registry};

use super::{fork_run_stall_watchdog, *};
use crate::test_support::test_app_state_with_isolated_storage;

/// Test-side capture of the watchdog module's WARN output: a
/// notice-only pass returns no report (denkhaus/work#2059), so the
/// tests observe the one output the pass owns — its WARN log lines.
struct WatchdogWarnCapture {
    run_ids: StdArc<StdMutex<Vec<String>>>,
    _guard:  tracing::subscriber::DefaultGuard,
}

impl WatchdogWarnCapture {
    /// The run IDs the captured WARNs named, in emission order.
    fn warned_run_ids(&self) -> Vec<String> {
        self.run_ids
            .lock()
            .expect("watchdog warn capture lock poisoned")
            .clone()
    }
}

struct WatchdogWarnLayer {
    run_ids: StdArc<StdMutex<Vec<String>>>,
}

impl<S: Subscriber> Layer<S> for WatchdogWarnLayer {
    fn on_event(&self, event: &TracingEvent<'_>, _ctx: SubscriberContext<'_, S>) {
        if !event
            .metadata()
            .target()
            .starts_with("fabro_server::server::fork_run_stall_watchdog")
        {
            return;
        }
        let mut visitor = RunIdVisitor::default();
        event.record(&mut visitor);
        if let Some(run_id) = visitor.run_id {
            self.run_ids
                .lock()
                .expect("watchdog warn capture lock poisoned")
                .push(run_id);
        }
    }
}

#[derive(Default)]
struct RunIdVisitor {
    run_id: Option<String>,
}

impl Visit for RunIdVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "run_id" {
            self.run_id = Some(format!("{value:?}"));
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "run_id" {
            self.run_id = Some(value.to_string());
        }
    }
}

/// Install a thread-local subscriber capturing the watchdog's WARNs.
fn capture_watchdog_warns() -> WatchdogWarnCapture {
    let run_ids = StdArc::new(StdMutex::new(Vec::new()));
    let layer = WatchdogWarnLayer {
        run_ids: StdArc::clone(&run_ids),
    };
    let guard = tracing::subscriber::set_default(Registry::default().with(layer));
    WatchdogWarnCapture {
        run_ids,
        _guard: guard,
    }
}

/// Seed one run row in the given status with `last_event_at_ms` offset
/// from now, through the store's own write path.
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
            graph:               fabro_types::RunGraph::new("stall"),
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

/// The incident shape: silence just past 90 minutes warns.
#[tokio::test]
async fn stall_watchdog_warns_runs_crossing_the_threshold() {
    let state = test_app_state_with_isolated_storage();
    let capture = capture_watchdog_warns();
    let run_id = RunId::new();
    seed_run_row(
        &state,
        &run_id,
        fabro_types::RunStatus::Running,
        ChronoDuration::minutes(-92),
    )
    .await;

    fork_run_stall_watchdog::stall_watchdog_pass(&state, Utc::now())
        .await
        .expect("watchdog pass must not fail");

    assert_eq!(
        capture.warned_run_ids(),
        vec![run_id.to_string()],
        "the silent running run is selected"
    );
}

/// Recent silence and terminal status never warn.
#[tokio::test]
async fn stall_watchdog_ignores_recent_and_terminal_runs() {
    let state = test_app_state_with_isolated_storage();
    let capture = capture_watchdog_warns();
    let recent = RunId::new();
    seed_run_row(
        &state,
        &recent,
        fabro_types::RunStatus::Running,
        ChronoDuration::minutes(-30),
    )
    .await;
    let terminal = RunId::new();
    seed_run_row(
        &state,
        &terminal,
        fabro_types::RunStatus::Succeeded {
            reason: fabro_types::SuccessReason::Completed,
        },
        ChronoDuration::minutes(-92),
    )
    .await;

    fork_run_stall_watchdog::stall_watchdog_pass(&state, Utc::now())
        .await
        .expect("watchdog pass must not fail");

    assert!(
        capture.warned_run_ids().is_empty(),
        "healthy running runs and silent terminal runs are not selected"
    );
}

/// Once-per-episode: the pass after the crossing pass warns nothing —
/// the run left the window (its last event is now older than the
/// window's far edge).
#[tokio::test]
async fn stall_watchdog_warns_once_per_episode() {
    let state = test_app_state_with_isolated_storage();
    let capture = capture_watchdog_warns();
    let run_id = RunId::new();
    // Silence at -95min: inside the first pass's window [t0-105, t0-90),
    // older than the second pass's far edge at (t0+15)-105 = t0-90.
    seed_run_row(
        &state,
        &run_id,
        fabro_types::RunStatus::Running,
        ChronoDuration::minutes(-95),
    )
    .await;

    // Anchor both passes on explicit clock values: pass 1 at t0, pass 2
    // one interval later.
    let t0 = Utc::now();
    fork_run_stall_watchdog::stall_watchdog_pass(&state, t0)
        .await
        .expect("first pass");
    let t1 = t0 + ChronoDuration::minutes(15);
    fork_run_stall_watchdog::stall_watchdog_pass(&state, t1)
        .await
        .expect("second pass");

    assert_eq!(
        capture.warned_run_ids(),
        vec![run_id.to_string()],
        "the crossing pass warns once; the follow-up pass stays silent"
    );
}

/// Owner-park arm (work#1345): seed a run row plus a stored projection
/// whose `status_updated_at` is the park timestamp, the way the
/// projector folds the park record.
async fn seed_parked_run(
    state: &AppState,
    run_id: &RunId,
    status: fabro_types::RunStatus,
    parked_at_offset: ChronoDuration,
) {
    let now = Utc::now();
    let mut projection = fabro_types::RunProjection::new(
        format!("{status:?} fixture"),
        fabro_types::RunSpec {
            run_id:              *run_id,
            settings:            fabro_types::WorkflowSettings::default(),
            graph:               fabro_types::RunGraph::new("owner-park"),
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
    projection.status_updated_at = now + parked_at_offset;

    let pool = state.stores.run_summaries.pool();
    let mut tx = pool.begin().await.expect("seed tx");
    fabro_store::RunSummaryStore::write_petri_run_row_on_connection(&mut tx, run_id, &projection)
        .await
        .expect("seed run row");
    let projection_json = serde_json::to_string(&projection).expect("projection json");
    sqlx::query(
        "INSERT INTO petri_projection (run_id, projection_json, fold_json, \
         positions_json, stream_seq, updated_at_ms) VALUES (?, ?, '{}', '{}', 0, 0) \
         ON CONFLICT(run_id) DO UPDATE SET projection_json = excluded.projection_json",
    )
    .bind(run_id.to_string())
    .bind(projection_json)
    .execute(&mut *tx)
    .await
    .expect("projection row seed");
    tx.commit().await.expect("seed commit");
}

fn owner_parked() -> fabro_types::RunStatus {
    fabro_types::RunStatus::Blocked {
        blocked_reason: fabro_types::BlockedReason::OwnerPending,
    }
}

/// An owner park crossing 24h surfaces once — the pinned claim's stuck
/// item is the emergency, not the run itself.
#[tokio::test]
async fn owner_park_watchdog_warns_aged_parks_once() {
    let state = test_app_state_with_isolated_storage();
    let capture = capture_watchdog_warns();
    let aged = RunId::new();
    seed_parked_run(
        &state,
        &aged,
        owner_parked(),
        ChronoDuration::hours(-24) + ChronoDuration::minutes(-5),
    )
    .await;
    let fresh = RunId::new();
    seed_parked_run(&state, &fresh, owner_parked(), ChronoDuration::hours(-1)).await;
    let quota = RunId::new();
    seed_parked_run(
        &state,
        &quota,
        fabro_types::RunStatus::Blocked {
            blocked_reason: fabro_types::BlockedReason::QuotaRateLimit,
        },
        ChronoDuration::hours(-24) + ChronoDuration::minutes(-5),
    )
    .await;

    let t0 = Utc::now();
    fork_run_stall_watchdog::owner_park_watchdog_pass(&state, t0)
        .await
        .expect("owner park pass must not fail");

    // Once per episode: the next interval's pass re-warns nothing.
    let t1 = t0 + ChronoDuration::minutes(15);
    fork_run_stall_watchdog::owner_park_watchdog_pass(&state, t1)
        .await
        .expect("second owner park pass");

    assert_eq!(
        capture.warned_run_ids(),
        vec![aged.to_string()],
        "only the aged owner park is selected, once per episode"
    );
}

/// Seed a petri_projection row whose fold carries the work#1194 refusal
/// marker at `refused_at_offset` — the way the projector leaves a refused
/// lifecycle transition on the fold state.
async fn seed_diverged_run(state: &AppState, run_id: &RunId, refused_at_offset: ChronoDuration) {
    let now = Utc::now();
    let refused_at_ms = (now + refused_at_offset).timestamp_millis();
    let fold_json = format!(
        r#"{{"status_refused":{{"from":{{"kind":"human_needed"}},"to":{{"kind":"succeeded","reason":"completed"}},"at":{refused_at_ms}}}}}"#,
    );
    let pool = state.stores.run_summaries.pool();
    let mut tx = pool.begin().await.expect("seed tx");
    sqlx::query(
        "INSERT INTO petri_projection (run_id, projection_json, fold_json, \
         positions_json, stream_seq, updated_at_ms) VALUES (?, '{}', ?, '{}', 0, 0) \
         ON CONFLICT(run_id) DO UPDATE SET fold_json = excluded.fold_json",
    )
    .bind(run_id.to_string())
    .bind(&fold_json)
    .execute(&mut *tx)
    .await
    .expect("seed projection fold");
    tx.commit().await.expect("seed commit");
}

/// THE DIVERGENCE DETECTOR PIN (denkhaus/work#1194): a folded refusal —
/// the stream's tail carrying a verdict the frozen summary does not —
/// surfaces once as it crosses the threshold, then stays silent.
#[tokio::test]
async fn status_divergence_watchdog_warns_refusals_crossing_the_threshold() {
    let state = test_app_state_with_isolated_storage();
    let capture = capture_watchdog_warns();
    let diverged = RunId::new();
    seed_diverged_run(&state, &diverged, ChronoDuration::minutes(-35)).await;
    let fresh = RunId::new();
    seed_diverged_run(&state, &fresh, ChronoDuration::minutes(-5)).await;

    let t0 = Utc::now();
    fork_run_stall_watchdog::status_divergence_watchdog_pass(&state, t0)
        .await
        .expect("divergence pass must not fail");

    // Once per episode: the next interval's pass re-warns nothing.
    let t1 = t0 + ChronoDuration::minutes(15);
    fork_run_stall_watchdog::status_divergence_watchdog_pass(&state, t1)
        .await
        .expect("second divergence pass");

    assert_eq!(
        capture.warned_run_ids(),
        vec![diverged.to_string()],
        "only the crossing refusal is selected, once per episode"
    );
}
