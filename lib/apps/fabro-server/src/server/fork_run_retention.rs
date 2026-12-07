//! Fork-only run-hygiene supervisors (ADR-0057 retired the scheduled
//! run retention: deleting a run is an operator action on a deletable
//! run, never a consequence of its age).
//!
//! Two arms remain, on one supervisor loop:
//!
//! - the removal reaper (every 15 minutes) finishes a delete the door already
//!   admitted and a crash left in `removing` — through the same
//!   `delete_run_internal(force)` tail the handler walks, so reaper and handler
//!   cannot drift;
//! - the sandbox-reap arm (every 15 minutes, work#1299's disk clock) removes a
//!   terminal run's SANDBOX and storage through Petri's lease ledger while
//!   every run record stays.
//!
//! Failure posture: FAIL-OPEN — a failing pass logs at WARN and retries
//! on the next tick; hygiene is never a reason to disturb the server.
//! Each pass logs its plan at INFO before acting (logging-strategy:
//! fixed message, data in fields).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use fabro_config::Storage;
use fabro_petri::prune::{self, PruneRequest};
use fabro_store::platform_records::{PlatformRecord, SandboxReapReason, SandboxReapedRecord};
use fabro_types::{RunId, RunSandboxInstance};
use tokio::task::JoinHandle;
use tokio::time;
use tracing::{Instrument as _, debug, error, info, info_span, warn};

use super::fork_system_stats::LastReapPass;
use super::{AppState, delete_run_internal, run_records, spawn_blocking};

/// Removal reaper (fabro-d616 arm b, 2026-10-20): rows the delete flow
/// left in status=removing — a crash mid-rm, or an error return after the
/// lifecycle transition — are FINISHED on a fast cadence. 15 minutes of
/// silence means no live delete is working the row any more.
const REMOVAL_REAPER_INTERVAL: Duration = Duration::from_mins(5);
const REMOVAL_REAPER_STUCK_AFTER: Duration = Duration::from_mins(15);

/// Sandbox-reap arm cadence (work#1299 disk clock, #168's grilled
/// design): every 15 minutes — statvfs is cheap, and a disk spike must
/// not wait for the 24h retention cadence.
const REAP_ARM_INTERVAL: Duration = Duration::from_mins(15);

/// Host-disk usage percent for the filesystem backing `path`. The brake
/// path must name the filesystem the docker data-root fills (inside the
/// server container `/` is the container overlay whose statvfs reports
/// the backing disk's real usage — work#2044). `None` when statvfs
/// fails — the pass logs that at ERROR (fail loud; the silent fail-open
/// brake watched the wrong disk through the 4th outage).
pub(super) fn disk_used_percent(path: &std::path::Path) -> Option<u64> {
    let stats = fs2::statvfs(path).ok()?;
    percent_used(stats.total_space(), stats.available_space())
}

/// Pure usage math for pins: used = total - available (saturating),
/// percent rounded down, `None` for a zero total.
pub(super) fn percent_used(total: u64, available: u64) -> Option<u64> {
    if total == 0 {
        return None;
    }
    let used = total.saturating_sub(available);
    Some(used * 100 / total)
}

/// The silence-alarm decision (work#2044): ERROR when the brake path is
/// at/above the threshold and the pass found nothing reapable. Pure for
/// pins; `threshold == 0` (brake off) never alarms.
pub(super) fn alarm_due(brake_used: Option<u64>, threshold: u64) -> bool {
    threshold > 0 && brake_used.is_some_and(|used| used >= threshold)
}

/// Candidate selection for the sandbox-reap arm (fabro-3377). Pure over/// the
/// run summaries: a run is a candidate when its sandbox may be
/// reaped — terminal `Succeeded`/`Failed`/`Dead`, terminal transition
/// older than the floor (or any age under an active disk brake), sandbox
/// instance present and not already removed (`retained != Some(false)`).
/// `HumanNeeded` (a human answers into the live sandbox) and resumable
/// quota-park runs are NEVER candidates; the brake widens the age
/// window, never the protection set. `floor_hours == 0` disables the
/// arm: no candidates at all. Oldest terminal transition first.
pub(super) fn reap_candidates(
    runs: &[fabro_types::Run],
    now: DateTime<Utc>,
    floor_hours: u64,
    brake_active: bool,
) -> Vec<RunId> {
    if floor_hours == 0 {
        return Vec::new();
    }
    let floor = chrono::Duration::hours(floor_hours.cast_signed());
    let mut candidates: Vec<(DateTime<Utc>, RunId)> = runs
        .iter()
        .filter_map(|run| {
            // Only unambiguous finishes: HumanNeeded waits for a human
            // answer into the live sandbox, a resumable park waits for a
            // resume, and everything active is out of reach. The
            // lifecycle.preserve flag is enforced by the pass itself (it
            // loads each candidate's projection, which summaries do not
            // carry — work#1324).
            if !matches!(
                run.lifecycle.status,
                fabro_types::RunStatus::Succeeded { .. }
                    | fabro_types::RunStatus::Failed { .. }
                    | fabro_types::RunStatus::Dead
            ) {
                return None;
            }
            let completed_at = run.timestamps.completed_at?;
            let age = now - completed_at;
            if age < floor && !brake_active {
                return None;
            }
            let instance = run
                .sandbox
                .as_ref()
                .and_then(fabro_types::RunSandbox::instance)?;
            if instance.retained == Some(false) {
                return None; // already removed
            }
            Some((completed_at, run.id))
        })
        .collect();
    candidates.sort();
    candidates.into_iter().map(|(_, id)| id).collect()
}

/// Fire-and-forget like the sibling supervisors in `serve.rs`: the loop
/// owns its shutdown through `AppState::shutdown_token()` (cancellation
/// pattern, not handle ownership).
pub(crate) fn spawn_run_retention_supervisor(state: Arc<AppState>) -> JoinHandle<()> {
    tokio::spawn(run_retention_supervisor(state).instrument(info_span!("run_retention_supervisor")))
}

async fn run_retention_supervisor(state: Arc<AppState>) {
    let shutdown = state.shutdown_token();
    info!("run hygiene supervisor started: removal reaper and sandbox reap");

    // Two cadences, one supervisor: the removal reaper every
    // REMOVAL_REAPER_INTERVAL, the sandbox-reap arm every
    // REAP_ARM_INTERVAL (work#1299's disk clock — statvfs is cheap).
    // Independent `interval_at` timers, each with its own first tick
    // after startup reconciliation.
    let next_reaper = time::Instant::now() + REMOVAL_REAPER_INTERVAL;
    let mut reaper = time::interval_at(next_reaper, REMOVAL_REAPER_INTERVAL);
    let next_reap_arm = time::Instant::now() + REAP_ARM_INTERVAL;
    let mut reap_arm = time::interval_at(next_reap_arm, REAP_ARM_INTERVAL);
    loop {
        tokio::select! {
            () = shutdown.cancelled() => break,
            _ = reaper.tick() => {
                removal_reaper_pass_logged(&state).await;
            }
            _ = reap_arm.tick() => {
                reap_sandboxes_pass_logged(&state).await;
            }
        }
    }
}

/// Fail-open wrapper: a failing pass logs and waits for the next tick —
/// retention is hygiene, never a reason to disturb the server.
async fn reap_sandboxes_pass_logged(state: &AppState) {
    if let Err(error) = reap_sandboxes_pass(state).await {
        warn!(%error, "sandbox reap pass failed");
    }
}

/// What one sandbox-reap pass did (work#1299 disk clock).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ReapPassStats {
    pub candidates: usize,
    pub reaped:     usize,
    pub preserved:  usize,
    /// Candidates whose sandbox was already absent — the expected
    /// idempotency case (work#1326): logged at debug, never an error.
    pub absent:     usize,
    pub failed:     usize,
    pub brake:      bool,
}

/// An absent-sandbox miss on the reap path: the prune's error chain says
/// the sandbox `was not found`. The expected idempotency case — the goal
/// state (sandbox gone) already holds — so the pass logs it at DEBUG and
/// counts it as `absent`, reserving WARN for reaps that actually failed
/// (work#1326: the 2026-11-14 ERROR wall of benign "Sandbox was not
/// found" lines around a clean pass).
pub(super) fn is_absent_sandbox(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        let text = cause.to_string();
        text.contains("was not found") && text.to_lowercase().contains("sandbox")
    })
}

/// The reaped run's host-workspace size, sampled BEFORE the prune (after
/// it the directory is gone): the pass's freed-bytes estimate. Blocking
/// walk on the supervisor's async loop, so it rides `spawn_blocking`.
async fn reap_workspace_bytes(state: &AppState, run_id: &RunId) -> u64 {
    let run_dir = Storage::new(state.server_storage_dir())
        .run_scratch(run_id)
        .root()
        .join("petri");
    match spawn_blocking(move || super::dir_size(&run_dir)).await {
        Ok(bytes) => bytes,
        Err(error) => {
            debug!(%error, %run_id, "sizing a reap candidate's workspace failed");
            0
        }
    }
}

/// One sandbox-reap pass (work#1299 disk clock, #168's grilled design):
/// reaps the SANDBOX of terminal runs past `terminal_sandbox_age_hours`
/// — containers, volumes, and the sandbox's host workspace, through
/// Petri's lease ledger — while every run record stays. The disk brake
/// (`disk_brake_percent`, 0 = off) widens the window below the age
/// floor, oldest-terminal-first; the protections (HumanNeeded,
/// resumable park in the candidate filter, `preserve` in this pass's
/// gate) hold under the brake.
/// `Ok(None)` = the arm is disabled (`terminal_sandbox_age_hours: 0`,
/// which also disables the brake — the brake only widens this arm's
/// window). Per-run failures WARN and fail open to the next tick.
pub(super) async fn reap_sandboxes_pass(state: &AppState) -> anyhow::Result<Option<ReapPassStats>> {
    let settings = state.server_settings().server.retention.clone();
    if settings.terminal_sandbox_age_hours == 0 {
        return Ok(None);
    }
    // The brake reads the filesystem the docker data-root fills
    // (`settings.disk_brake_path`, default `/`: inside the server
    // container that is the container overlay reporting the backing
    // disk's real usage — work#2044; the storage volume can sit on a
    // DIFFERENT disk than the container layers, and when it does the
    // storage-dir statvfs watches 29 % while the layers fill 100 %).
    let brake_path = std::path::PathBuf::from(&settings.disk_brake_path);
    let brake_used = disk_used_percent(&brake_path);
    if brake_used.is_none() {
        error!(
            path = %settings.disk_brake_path,
            "disk brake path statvfs failed; the brake is inert this pass (work#2044)"
        );
    }
    let brake_active = settings.disk_brake_percent > 0
        && brake_used.is_some_and(|used| used >= settings.disk_brake_percent);
    let storage_used = disk_used_percent(&state.server_storage_dir());
    let now = Utc::now();
    let runs = state
        .stores
        .run_summaries
        .list_all(now)
        .await
        .map_err(|error| anyhow::anyhow!("reap arm listing runs failed: {error:?}"))?;

    // The candidate filter is pure (its own pin family); this pass owns
    // the instances the candidates named and the reason each was taken.
    let floor = chrono::Duration::hours(settings.terminal_sandbox_age_hours.cast_signed());
    let mut instances = HashMap::new();
    for run in &runs {
        let Some(instance) = run
            .sandbox
            .as_ref()
            .and_then(fabro_types::RunSandbox::instance)
        else {
            continue;
        };
        let age_past_floor = run
            .timestamps
            .completed_at
            .is_some_and(|completed| now - completed >= floor);
        let reason = if age_past_floor {
            SandboxReapReason::TerminalAge
        } else {
            SandboxReapReason::DiskBrake
        };
        instances.insert(run.id, (instance.clone(), reason));
    }
    let candidates = reap_candidates(
        &runs,
        now,
        settings.terminal_sandbox_age_hours,
        brake_active,
    );
    info!(
        candidates = candidates.len(),
        floor_hours = settings.terminal_sandbox_age_hours,
        brake_active,
        brake_path = %settings.disk_brake_path,
        brake_path_used = brake_used,
        storage_used = storage_used,
        "sandbox reap arm plan"
    );

    // The silence alarm (work#2044): disk pressure at/above the brake
    // threshold with NOTHING reapable means every candidate is protected
    // or the floor holds the weight — the operator must hear it at ERROR
    // instead of finding the disk full an hour later.
    if candidates.is_empty() && alarm_due(brake_used, settings.disk_brake_percent) {
        error!(
            brake_path = %settings.disk_brake_path,
            brake_path_used = brake_used,
            threshold = settings.disk_brake_percent,
            "sandbox reap arm found nothing to reap while the brake path exceeds the threshold — reduce the fire cadence, shrink the floor, or enlarge the disk (work#2044)"
        );
    }

    let mut reaped = 0usize;
    let mut preserved = 0usize;
    let mut absent = 0usize;
    let mut failed = 0usize;
    let mut freed_bytes = 0u64;
    for run_id in &candidates {
        let Some((instance, reason)) = instances.get(run_id) else {
            continue;
        };
        // Preserve gate (work#1324): the summary `Run` the candidate
        // filter reads cannot carry `environment.lifecycle.preserve`, so
        // the pass — the executor of the reap — loads the candidate's
        // projection (the same read the retained-mark write does) and
        // skips preserve-flagged runs. Fail-closed: an unreadable
        // projection blocks the reap, like the triage gate — protection
        // must never be lost to a read error.
        match run_preserved(state, run_id).await {
            Ok(true) => {
                info!(
                    %run_id,
                    "preserve flag set; skipping the sandbox reap (work#1324)"
                );
                preserved += 1;
                continue;
            }
            Ok(false) => {}
            Err(error) => {
                warn!(
                    %error,
                    %run_id,
                    "preserve gate could not read the projection; blocking the reap"
                );
                failed += 1;
                continue;
            }
        }
        let workspace_bytes = reap_workspace_bytes(state, run_id).await;
        match reap_run_sandbox(state, run_id, instance, *reason).await {
            Ok(()) => {
                reaped += 1;
                freed_bytes += workspace_bytes;
            }
            // The expected idempotency case (work#1326): the sandbox was
            // already gone, so the goal state holds — DEBUG, never WARN or
            // ERROR, or a clean pass buries itself in a noise wall.
            Err(error) if is_absent_sandbox(&error) => {
                debug!(
                    %run_id,
                    %error,
                    "sandbox reap found the sandbox already absent; idempotent miss"
                );
                absent += 1;
            }
            Err(error) => {
                warn!(
                    %error,
                    %run_id,
                    "sandbox reap failed; retrying next tick"
                );
                failed += 1;
            }
        }
    }
    let disk_percent = disk_used_percent(&state.server_storage_dir());
    let stats = ReapPassStats {
        candidates: candidates.len(),
        reaped,
        preserved,
        absent,
        failed,
        brake: brake_active,
    };
    // The reap arm's visibility (work#1326, split per the logging
    // strategy at the work#1386 review): the DEGRADED shapes — a brake
    // pass or failed deletions — warn; the routine free-bytes audit
    // stays INFO with the same structured fields.
    if failed > 0 || brake_active {
        warn!(
            reaped,
            preserved,
            absent,
            failed,
            freed_bytes,
            disk_used_percent = disk_percent,
            brake = brake_active,
            "sandbox reap arm pass freed bytes"
        );
    } else {
        info!(
            reaped,
            preserved, absent, failed, "sandbox reap arm pass complete"
        );
    }
    record_last_reap_pass(state, &stats, freed_bytes, disk_percent);
    Ok(Some(stats))
}

/// Remember the executed pass for the stats door (work#1326): the
/// `/system/stats` handler answers "what did the last reap pass free"
/// from this cell. Poisoned-lock or arm-disabled states simply leave the
/// previous pass visible.
fn record_last_reap_pass(
    state: &AppState,
    stats: &ReapPassStats,
    freed_bytes: u64,
    disk_used_percent: Option<u64>,
) {
    if let Ok(mut cell) = state.last_reap_pass.write() {
        *cell = Some(LastReapPass {
            finished_at: Utc::now(),
            reaped: stats.reaped,
            absent: stats.absent,
            failed: stats.failed,
            freed_bytes,
            disk_used_percent,
            brake: stats.brake,
        });
    }
}

/// The preserve gate's read (work#1324): does the run's projection carry
/// `environment.lifecycle.preserve`? `delete_run_internal` gates the
/// manual delete and the retention pass on the same flag — the reap arm
/// must not be the one path that ignores it.
async fn run_preserved(state: &AppState, run_id: &RunId) -> anyhow::Result<bool> {
    Ok(run_records::projection(state, *run_id)
        .await?
        .is_some_and(|projection| {
            projection
                .spec()
                .settings
                .run
                .environment
                .lifecycle
                .preserve
        }))
}

/// Reaps ONE run's sandbox: the lease-ledger prune (never a provider
/// call of the server's own), then the durable marks — the
/// `sandbox.reaped` platform record (the stream's truth) and the stored
/// projection's `retained: false` (the cursor the candidate filter
/// Fail-open wrapper for the reaper: a failing pass logs and waits
/// Reaps ONE run's sandbox: the lease-ledger prune (never a provider
/// call of the server's own), then the durable marks — the
/// `sandbox.reaped` platform record (the stream's truth) and the stored
/// projection's `retained: false` (the cursor the candidate filter
/// reads; the projection fold carries the same state for live reads).
async fn reap_run_sandbox(
    state: &AppState,
    run_id: &RunId,
    instance: &RunSandboxInstance,
    reason: SandboxReapReason,
) -> anyhow::Result<()> {
    let sandbox = state
        .load_sandbox_provider_config(&instance.provider)
        .await
        .map_err(|error| anyhow::anyhow!("loading provider config: {error:#}"))?;
    let run_dir = Storage::new(state.server_storage_dir())
        .run_scratch(run_id)
        .root()
        .join("petri");
    prune::prune(PruneRequest {
        sandbox,
        run_id: run_id.to_string(),
        run_dir,
        store: state.petri_runs.shared_store(),
        provider: instance.provider.clone(),
    })
    .await
    .map_err(|error| anyhow::anyhow!("petri lease-ledger prune: {error:?}"))?;

    state
        .stores
        .run_summaries
        .platform_records()
        .append(
            run_id,
            &PlatformRecord::SandboxReaped(SandboxReapedRecord {
                provider: instance.provider.clone(),
                provider_id: instance.runtime.id.clone(),
                reason,
            }),
            None,
        )
        .await
        .map_err(|error| anyhow::anyhow!("appending sandbox.reaped: {error:?}"))?;

    // The durable cursor: fold retained=false into the stored projection
    // row (zero migration — summary_json carries the whole sandbox).
    if let Some(projection) = run_records::projection(state, *run_id)
        .await
        .map_err(|error| anyhow::anyhow!("loading projection: {error:#}"))?
    {
        let mut projection = (*projection).clone();
        if let Some(sandbox) = projection.sandbox.as_mut() {
            sandbox.set_retained(false);
        }
        let pool = state.stores.run_summaries.pool();
        let mut transaction = pool
            .begin()
            .await
            .map_err(|error| anyhow::anyhow!("summary write tx for the reap mark: {error:?}"))?;
        fabro_store::RunSummaryStore::write_petri_run_row_on_connection(
            &mut transaction,
            run_id,
            &projection,
        )
        .await
        .map_err(|error| anyhow::anyhow!("writing the reap mark: {error:?}"))?;
        transaction
            .commit()
            .await
            .map_err(|error| anyhow::anyhow!("committing the reap mark: {error:?}"))?;
    }
    Ok(())
}

/// for the next tick.
async fn removal_reaper_pass_logged(state: &AppState) {
    if let Err(error) = removal_reaper_pass(state, Utc::now()).await {
        warn!(%error, "removal reaper pass failed");
    }
}

/// One removal-reaper pass: finish the delete of every run stuck in
/// `removing` with no event for over [`REMOVAL_REAPER_STUCK_AFTER`]. The
/// pass re-enters the handler's own `delete_run_internal(force)` — the
/// same tail the manual delete walks (sandbox prune skipped where the
/// original delete already attempted it, dir removal, store rows, and
/// now the tombstone), so reaper and handler cannot drift. `Ok(count)` =
/// runs finished; individual failures warn and fail open.
pub(super) async fn removal_reaper_pass(
    state: &AppState,
    now: DateTime<Utc>,
) -> anyhow::Result<usize> {
    let cutoff_ms =
        (now - chrono::Duration::from_std(REMOVAL_REAPER_STUCK_AFTER)?).timestamp_millis();
    let stuck = state
        .stores
        .run_summaries
        .stuck_removing_run_ids(cutoff_ms)
        .await?;
    if stuck.is_empty() {
        return Ok(0);
    }
    info!(
        stuck = stuck.len(),
        stuck_after_mins = REMOVAL_REAPER_STUCK_AFTER.as_secs() / 60,
        "removal reaper plan: finishing stuck run deletes"
    );
    let mut finished = 0;
    for run_id in stuck {
        match delete_run_internal(state, run_id, true).await {
            Ok(_) => finished += 1,
            Err(error) => warn!(
                run_id = %run_id,
                error = error.detail(),
                "removal reaper could not finish a stuck delete; retrying next tick"
            ),
        }
    }
    info!(finished, "removal reaper pass complete");
    Ok(finished)
}
