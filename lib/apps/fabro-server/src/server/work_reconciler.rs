//! The work reconciler (ADR-0032): heals claim ledger, tracker projection
//! and outbox after crashes and outages.
//!
//! One periodic pass per project, all directions:
//!
//! The first pass waits out a boot delay (denkhaus/work#1607): the
//! boot burst — outbox drain, marker healing, every project's first
//! label collection — must not land in the boot minute that the rest
//! of the stack and a bench's first creates spend the shared GitHub
//! App rate budget on.
//!
//! - **Outbox drain** (the projection's ONE owner, denkhaus/work#1857): due
//!   `claim.projected` / `claim.cleared` jobs are applied against the tracker
//!   and completed, or failed with backoff. The completion writes the claim's
//!   projection marker (`label_projected_at` / `label_cleared_at`) in the same
//!   transaction.
//! - **Marker healing (DB -> tracker)**: a live claim whose projection marker
//!   is missing or older than the grace window gets its run-id label
//!   re-asserted and is marked; an awaiting-merge claim without a clear marker
//!   is cleared once and marked. A fresh marker costs no forge call — forge
//!   writes stay proportional to claim transitions, never to time (the per-pass
//!   sweep was the standing tracker-quota consumer, denkhaus/work#1838).
//! - **tracker-independent orphans**: a claim whose run record is gone releases
//!   after the grace window; a `blocked(soft_stop)` park's claim releases on
//!   the next pass UNLESS the parked run carries an open pull request — that
//!   claim stays for the merge ladder (the work#2147 carve-out)
//!   (denkhaus/work#2091: "next run re-enters" is true by construction, the
//!   park record stays for the human); a refused verdict releases a FINISHED
//!   park's claim too (denkhaus/work#2225: the queue admits finished parks,
//!   work#2155, so the adjudicator can refuse a non-terminal run — the refusal
//!   outranks the park, the open item returns to the queue); a claim whose run
//!   is terminal releases on the acceptance fold's release arms — a refused
//!   verdict or a stuck window fires IN THE SAME PASS whatever pull request the
//!   projection carries, the verdict outranking the awaiting-merge routing
//!   (denkhaus/work#2168 clause 1) — and otherwise moves to `awaiting_merge`
//!   (PR open) or holds for the adjudicator (no PR — the failed family releases
//!   pre-verdict, denkhaus/work#1620) — run status is the truth, wall-clock age
//!   is not (no 6-hour timer). An `awaiting_merge` claim whose integration
//!   evidence is recorded (the `closable` verdict, an observed-merged PR) LANDS
//!   (denkhaus/work#2071): a merged PR can no longer pin the lane while a
//!   closing pass that never runs holds the only land path.
//! - **Label GC**: run-id labels with no issue are deleted — per project, when
//!   a clear was recorded since the last collection, otherwise at most hourly.
//! - **Stale-mirror refresh** (denkhaus/work#2130): the project's linked items
//!   whose materialized view rows passed the deletion door's freshness
//!   threshold are re-read from the forge, so a run's deletion verdict clears
//!   its stale flag within one pass — not at the next (at most hourly) mirror
//!   refresh.
//!
//! The tracker resolves LAZILY (denkhaus/work#2167): a pass touches the
//! forge only when a tracker-dependent arm has work for it — the outbox
//! drain, the bench sweep, the closed-item checks, the label heal and
//! clear, the label collections — at most one resolution per project
//! per pass, a failed resolution cached for the pass. The store-side
//! arms — the verdict releases, the lands, the stuck window, the orphan
//! and soft-stop releases — run REGARDLESS of tracker availability: a
//! dark forge defers the forge work (counted as `tracker_gated_skips`
//! and warned per pass), it never suspends the release machinery
//! line-wide (the old whole-pass gate held five refused claims ~36 h
//! past their verdicts through the 2026-12-10 quota window).
//!
//! The DB stays the authority: every tracker write here is idempotent, and a
//! failed pass retries on the next tick.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Duration, Utc};
use fabro_store::platform_records::{PlatformRecord, RunNoticeRecord, WorkLandedRecord};
use fabro_types::{PUBLISH_SWEEP_SOURCE, RunNoticeCode, RunNoticeLevel};
use fabro_work::{ClaimState, ProjectionMarker, TrackerProvider};
use tokio::task::JoinHandle;
use tokio::time::{MissedTickBehavior, interval, sleep};

use crate::server::AppState;

/// The reconciler's pass cadence — the heartbeat the flow plane's
/// liveness verdict measures against (denkhaus/work#2170: the stall
/// window is declared as a multiple of this, never a prose constant).
pub(crate) const PASS_INTERVAL: Duration = Duration::seconds(30);
/// How long the first pass waits after boot (denkhaus/work#1607):
/// tokio's `interval` fires its first tick immediately, so without the
/// delay the boot pass — the outbox drain, marker healing, and every
/// project's FIRST label collection — lands inside the same boot minute
/// the rest of the stack (installation-token mint, startup reads, a
/// bench's first specimen creates) spends the shared GitHub App rate
/// budget on, and the burst trips the secondary limit for everyone
/// (2026-11-22: a 641s window announced within 5s of container start
/// reddened the deploy-window bench's first create while every platform
/// check stayed green). The delay mirrors the sibling supervisors'
/// startup wait (the run-stall watchdog's five minutes): healing is
/// idempotent and holds by default, so a later first pass only shifts
/// WHEN the boot burst runs, never what it does. Also the flow plane's
/// default grace anchor (denkhaus/work#2170): the first pass cannot
/// precede it, so the fresh-startup grace derives from it.
pub(crate) const RECONCILER_BOOT_DELAY: Duration = Duration::minutes(5);
const ORPHAN_GRACE: Duration = Duration::minutes(30);
const OUTBOX_BATCH: u32 = 20;
/// How many stranded runs the publish arm offers to a re-drive at most
/// per pass (denkhaus/work#1952); the set is ordered newest first.
const PUBLISH_STRAND_BATCH: u32 = 64;
/// Age at which a claim's projection marker counts as stale and the
/// sweep re-asserts the label (denkhaus/work#1857).
const LABEL_GRACE: Duration = Duration::hours(1);
/// The periodic label collection of a project with no recorded clear.
const LABEL_GC_INTERVAL: Duration = Duration::hours(1);
/// How long a failed label collection waits before its retry.
const LABEL_GC_RETRY: Duration = Duration::minutes(5);
/// How often a granted or active claim's item is re-read LIVE at the
/// tracker for the closed-item release (denkhaus/work#2153). The read
/// costs one tracker call per live claim; the bound keeps a parked
/// run's claim from costing one per pass while a claim on a closed
/// item still frees within the interval.
const CLOSED_ITEM_CHECK_INTERVAL: Duration = Duration::minutes(15);
/// How long a claim's last closed-item check stays recorded after its
/// claim left the ledger's live set: pruned bookkeeping, nothing else.
const CLOSED_ITEM_CHECK_MEMORY: Duration = Duration::hours(24);

/// Per-project label-GC bookkeeping (denkhaus/work#1857). The reconciler
/// keeps no other per-project state: a pass reads the projects fresh
/// each tick, so the schedule lives beside the pass in the app state.
#[derive(Debug, Default)]
pub(crate) struct LabelGcSchedule {
    projects: Mutex<HashMap<String, LastLabelGc>>,
}

/// One project's collection record.
#[derive(Debug, Clone, Copy)]
struct LastLabelGc {
    /// When the last SUCCESSFUL collection started; `None` until the
    /// first success in this process.
    succeeded_at:    Option<DateTime<Utc>>,
    /// The earliest instant another collection may start.
    next_attempt_at: DateTime<Utc>,
}

impl LabelGcSchedule {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, LastLabelGc>> {
        // A panic in the short critical section below poisons the lock;
        // the map is a schedule cache, so the last intact state is the
        // right thing to keep serving.
        self.projects
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Whether the project's label collection may run at `now`.
    /// `latest_clear` is the newest clear marker among the project's
    /// claims: a clear after the last SUCCESSFUL collection is due as
    /// soon as the retry window allows, everything else waits for the
    /// interval.
    fn is_due(
        &self,
        project_id: &str,
        now: DateTime<Utc>,
        latest_clear: Option<DateTime<Utc>>,
    ) -> bool {
        let Some(last) = self.lock().get(project_id).copied() else {
            // Never collected in this process: one collection, then the
            // schedule takes over.
            return true;
        };
        if now < last.next_attempt_at {
            return false;
        }
        let cleared_since =
            latest_clear.is_some_and(|cleared| last.succeeded_at.is_none_or(|at| cleared > at));
        let interval_elapsed = last
            .succeeded_at
            .is_none_or(|at| now >= at + LABEL_GC_INTERVAL);
        cleared_since || interval_elapsed
    }

    /// A successful collection that started at `at`: a clear recorded
    /// after `at` is due at once, everything else waits for the interval
    /// (no retry gate — the gate is a failure backoff only).
    fn record_success(&self, project_id: &str, at: DateTime<Utc>) {
        self.lock().insert(project_id.to_string(), LastLabelGc {
            succeeded_at:    Some(at),
            next_attempt_at: at,
        });
    }

    /// A failed collection attempted at `at`: the previous success (if
    /// any) stays the reference for "a clear since the last collection",
    /// and the forge is asked again after the short retry window.
    fn record_failure(&self, project_id: &str, at: DateTime<Utc>) {
        let mut projects = self.lock();
        let succeeded_at = projects.get(project_id).and_then(|last| last.succeeded_at);
        projects.insert(project_id.to_string(), LastLabelGc {
            succeeded_at,
            next_attempt_at: at + LABEL_GC_RETRY,
        });
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ReconcileReport {
    pub projects:               usize,
    /// Outbox jobs completed this pass (each leaves its claim marker).
    pub outbox_applied:         usize,
    pub outbox_failed:          usize,
    /// Live claims whose MISSING or STALE marker the sweep healed
    /// (denkhaus/work#1857) — no longer a count of every live claim.
    pub labels_set:             usize,
    /// Awaiting-merge claims the sweep cleared because no clear marker
    /// was recorded.
    pub labels_cleared:         usize,
    pub orphans_released:       usize,
    pub terminal_moved:         usize,
    /// Awaiting-merge claims the sweep landed because their run's
    /// integration evidence is recorded (denkhaus/work#2071): a merged
    /// PR can no longer pin the lane awaiting a close that never ran.
    pub merged_landed:          usize,
    /// Awaiting-merge claims whose stall escalated to the operator this
    /// pass (denkhaus/work#2141): one `run.notice` record per episode,
    /// appended when the claim held past the escalation bound.
    pub merge_stalls_escalated: usize,
    /// Run-id labels deleted by the label collections that ran.
    pub labels_gc:              u64,
    /// Runs the publish arm found stranded this pass — the
    /// unpublished-run listing (denkhaus/work#1952).
    pub publish_stranded:       usize,
    /// Stranded publishes the arm re-drove onto the origin (a push, or
    /// an out-of-band branch the record healed).
    pub publishes_redriven:     usize,
    /// Runs the breaker flipped to the publish park this pass.
    pub publishes_parked:       usize,
    /// Publish-parked runs the sweep resumed to succeeded this pass.
    pub publishes_resumed:      usize,
    /// Stale linked-item mirror rows this pass refreshed through the
    /// forge (denkhaus/work#2130): the deletion verdict's stale flag
    /// clears within one pass instead of the next mirror refresh.
    pub mirror_refreshed:       usize,
    /// Bench-roundtrip items the sweep closed this pass (denkhaus/work#2023):
    /// filings of bench-originated runs whose run ended, closed so the
    /// production forge accumulates no probe debris.
    pub bench_items_closed:     usize,
    /// Granted or active claims the pass released because the tracker
    /// closed their item (denkhaus/work#2153): counted beside
    /// `orphans_released`, which counts every release.
    pub closed_claims_released: usize,
    /// Tracker-dependent arm invocations the pass SKIPPED because the
    /// project's forge was unavailable (denkhaus/work#2167): the outbox
    /// drain, the bench-item sweep, the per-claim closed-item checks,
    /// label heals and clears, and the label collections. The
    /// store-side arms — the verdict releases, the lands, the stuck
    /// window — run REGARDLESS of tracker availability and are never
    /// counted here: a dark forge defers forge work, it never suspends
    /// the release machinery.
    pub tracker_gated_skips:    usize,
}

pub(crate) fn spawn(state: Arc<AppState>) -> JoinHandle<()> {
    spawn_with_boot_delay(state, RECONCILER_BOOT_DELAY)
}

/// The test seam over [`spawn`]: the boot delay is the behavior under
/// test, so it is the one knob. The wait races shutdown the way the
/// sibling supervisors' startup delays do — a shutdown during the
/// delay never runs a pass.
pub(crate) fn spawn_with_boot_delay(state: Arc<AppState>, boot_delay: Duration) -> JoinHandle<()> {
    tokio::spawn(async move {
        let shutdown = state.shutdown_token();
        tokio::select! {
            () = shutdown.cancelled() => return,
            () = sleep(boot_delay.to_std().expect("boot delay is valid")) => {}
        }
        tracing::info!(
            boot_delay_secs = boot_delay.num_seconds(),
            "work reconciler: boot delay elapsed, first pass starts"
        );
        let mut ticker = interval(PASS_INTERVAL.to_std().expect("pass interval is valid"));
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            if state.is_shutting_down() {
                break;
            }
            let report = run_pass(&state).await;
            // The flow plane's heartbeat stamp (denkhaus/work#2170): a
            // COMPLETED pass is the liveness fact the pass-age verdict
            // measures. A pass that hangs or a loop that dies leaves
            // the clock frozen — exactly the wedge the verdict alarms.
            state.flow_plane_clock.record_pass(Utc::now());
            tracing::debug!(?report, "work reconciler pass");
        }
    })
}

pub(crate) async fn run_pass(state: &AppState) -> ReconcileReport {
    let mut report = ReconcileReport::default();
    // The closed-item bookkeeping of claims long gone (work#2153): a
    // record outlives its use by nothing, the map stays bounded.
    closed_item_checks()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .retain(|_, checked_at| *checked_at > Utc::now() - CLOSED_ITEM_CHECK_MEMORY);
    // The publish-strand sweep first (denkhaus/work#1952): it reads the
    // runs store, not the work store, so a work-store read failure must
    // not strand publishes behind it.
    reconcile_run_publish(state, &mut report).await;
    let Ok(projects) = state.work_store().projects().await else {
        tracing::warn!("work reconciler: project read failed");
        return report;
    };
    report.projects = projects.len();
    // The acceptance fold's verdict maps (denkhaus/work#1555): read
    // once per pass, shared by every claim of every project — one
    // indexed SELECT per field over the materialized latest-verdict
    // table (work#1621); the per-run `latest_verdict_of_run` is the
    // same O(1) lookup, but the batch form stays one read per pass.
    // A read failure degrades to EMPTY maps: without verdicts nothing
    // releases (the hold posture — a failed read never frees an item),
    // and the next pass re-reads.
    let (merge_verdicts, closable_verdicts) = match super::acceptance::verdict_maps(state).await {
        Ok(maps) => maps,
        Err(error) => {
            tracing::warn!(
                error = ?error,
                "work reconciler: verdict map read failed; claims hold this pass"
            );
            Default::default()
        }
    };
    for project in projects {
        // The pass's lazily resolved tracker (denkhaus/work#2167): the
        // forge resolves only when a tracker-dependent arm needs it,
        // at most once per pass, the answer — a DARK forge included —
        // cached for the pass. The store-side claim arms below never
        // consult this.
        let mut tracker_cache = PassTracker::Unneeded;
        let mut skipped_arms = 0usize;

        match pass_tracker(state, &project, &mut tracker_cache).await {
            Some(tracker) => {
                report.outbox_applied += drain_outbox(state, &project, tracker.as_ref()).await;
                report.bench_items_closed +=
                    sweep_bench_filed_items(state, &project, tracker.as_ref()).await;
            }
            // Two arms behind this gate: the outbox drain and the
            // bench-item sweep.
            None => skipped_arms += 2,
        }

        match state.work_store().active_claims(&project.project_id).await {
            Ok(claims) => {
                for claim in claims {
                    match claim.state {
                        ClaimState::Granted | ClaimState::Active => {
                            // The outbox owns the projection
                            // (denkhaus/work#1857): the sweep asks the
                            // row first and calls the forge only when the
                            // marker is missing (never projected, or the
                            // outbox is still backing off) or older than
                            // the grace window.
                            // The closed-item release (denkhaus/work#2153)
                            // first: a closed item takes no re-projected
                            // claim label, and nothing below it runs for
                            // a released claim. Tracker-dependent (the
                            // live item read), so it sits behind the lazy
                            // gate — the due claim the forge cannot serve
                            // retries next pass (denkhaus/work#2167).
                            if closed_item_check_due(&claim, Utc::now()) {
                                match pass_tracker(state, &project, &mut tracker_cache).await {
                                    Some(tracker) => {
                                        if release_if_closed_at_tracker(
                                            state,
                                            &project,
                                            tracker.as_ref(),
                                            &claim,
                                            &mut report,
                                        )
                                        .await
                                        {
                                            continue;
                                        }
                                    }
                                    None => skipped_arms += 1,
                                }
                            }
                            if claim
                                .label_projected_at
                                .is_none_or(|marked| marked < Utc::now() - LABEL_GRACE)
                            {
                                match pass_tracker(state, &project, &mut tracker_cache).await {
                                    Some(tracker) => {
                                        match tracker
                                            .project_claim(
                                                &project,
                                                &claim.item_key,
                                                &claim.run_id.to_string(),
                                            )
                                            .await
                                        {
                                            Ok(()) => {
                                                match state
                                                    .work_store()
                                                    .mark_label_projected(
                                                        &claim.claim_id,
                                                        Utc::now(),
                                                    )
                                                    .await
                                                {
                                                    // Counted only once the marker
                                                    // landed: an unmarked projection
                                                    // is a projection the next pass
                                                    // repeats.
                                                    Ok(()) => report.labels_set += 1,
                                                    Err(error) => tracing::warn!(
                                                        claim_id = %claim.claim_id,
                                                        error = ?error,
                                                        "work reconciler: claim projection marker write failed"
                                                    ),
                                                }
                                            }
                                            Err(error) => tracing::warn!(
                                                claim_id = %claim.claim_id,
                                                error = ?error,
                                                "work reconciler: claim projection retry failed"
                                            ),
                                        }
                                    }
                                    None => skipped_arms += 1,
                                }
                            }
                            reconcile_run_state(
                                state,
                                &project,
                                &claim,
                                (&merge_verdicts, &closable_verdicts),
                                &mut report,
                            )
                            .await;
                        }
                        ClaimState::AwaitingMerge => {
                            // The PR state of the chain, read through the
                            // acceptance fold (denkhaus/work#1555): the
                            // refused arm releases exactly the fold's
                            // `merge_refused` state, and the
                            // `closed_unlanded` arm heals the stuck
                            // window — an item the tracker closed while
                            // this claim still holds it must not pin the
                            // item forever (the close verb's two-phase
                            // failure window, work#1463). Integration
                            // evidence (a `closable` verdict, an
                            // observed-merged PR) outranks a stale
                            // refusal INSIDE the fold — and it LANDS the
                            // claim (denkhaus/work#2071): a PR the
                            // platform recorded merged must not pin the
                            // lane by construction while a closing pass
                            // that never runs holds the only land path.
                            let fold = match super::acceptance::live_claim_fold(
                                state,
                                &claim,
                                (&merge_verdicts, &closable_verdicts),
                                None,
                            )
                            .await
                            {
                                Ok(fold) => fold,
                                Err(error) => {
                                    tracing::warn!(
                                        claim_id = %claim.claim_id,
                                        error = ?error,
                                        "work reconciler: acceptance fold read failed; claim holds"
                                    );
                                    continue;
                                }
                            };
                            match reconciler_disposition(fold) {
                                ReconcilerDisposition::Release(reason) => {
                                    match state.work_store().release(&claim.claim_id, reason).await
                                    {
                                        Ok(_released) => report.orphans_released += 1,
                                        Err(error) => tracing::warn!(
                                            claim_id = %claim.claim_id,
                                            release = %reason,
                                            error = ?error,
                                            "work reconciler: fold release failed"
                                        ),
                                    }
                                    continue;
                                }
                                ReconcilerDisposition::Land => {
                                    // The claim's integration evidence is
                                    // recorded (denkhaus/work#2071): the
                                    // merger integrated (a `closable`
                                    // verdict) or the platform observed
                                    // the PR merged, and no closing pass
                                    // consumed it. LAND — never release:
                                    // the work IS in the target, so the
                                    // land bookkeeping stands and the
                                    // item's fold reads the
                                    // landed-but-open class (the closing
                                    // pass's own input) instead of a live
                                    // claim pinning the lane. The land
                                    // record mirrors the close door's
                                    // (best effort: a failed append
                                    // retries never — the claim row is
                                    // the authority).
                                    match state
                                        .work_store()
                                        .land(&claim.claim_id, claim.pr_url.as_deref())
                                        .await
                                    {
                                        Ok(_landed) => {
                                            report.merged_landed += 1;
                                            if let Err(error) = super::run_records::append(
                                                state,
                                                claim.run_id,
                                                PlatformRecord::WorkLanded(WorkLandedRecord {
                                                    claim_id:   claim.claim_id.clone(),
                                                    project_id: claim.project_id.clone(),
                                                    item_key:   claim.item_key.clone(),
                                                }),
                                            )
                                            .await
                                            {
                                                tracing::warn!(
                                                    claim_id = %claim.claim_id,
                                                    run_id = %claim.run_id,
                                                    error = ?error,
                                                    "work reconciler: land record append failed"
                                                );
                                            }
                                        }
                                        Err(error) => tracing::warn!(
                                            claim_id = %claim.claim_id,
                                            error = ?error,
                                            "work reconciler: merged-claim land failed"
                                        ),
                                    }
                                }
                                ReconcilerDisposition::CloseInput | ReconcilerDisposition::None => {
                                    // The lane-backpressure escalation
                                    // (denkhaus/work#2141): a claim that
                                    // has HELD here past the bound — the
                                    // 2026-12-11 production stall kept
                                    // the whole develop lane ungrantable
                                    // for ~6 hours with no operator-
                                    // visible record — names the stall on
                                    // the blocking run's stream, once per
                                    // episode. The lane stays blocked
                                    // either way; the escalation makes the
                                    // block visible instead of silent.
                                    if escalate_awaiting_merge_stall(state, &claim).await {
                                        report.merge_stalls_escalated += 1;
                                    }
                                }
                            }
                            // The label is removed at run end; the PR carries
                            // the pending state. Cleared ONCE: the clear
                            // marker (the outbox's or this arm's) keeps
                            // every later pass off the forge
                            // (denkhaus/work#1857). Tracker-dependent, so
                            // behind the lazy gate (denkhaus/work#2167).
                            if claim.label_cleared_at.is_none() {
                                match pass_tracker(state, &project, &mut tracker_cache).await {
                                    Some(tracker) => {
                                        match tracker
                                            .clear_claim(
                                                &project,
                                                &claim.item_key,
                                                &claim.run_id.to_string(),
                                            )
                                            .await
                                        {
                                            Ok(()) => {
                                                match state
                                                    .work_store()
                                                    .mark_label_cleared(&claim.claim_id, Utc::now())
                                                    .await
                                                {
                                                    Ok(()) => report.labels_cleared += 1,
                                                    Err(error) => tracing::warn!(
                                                        claim_id = %claim.claim_id,
                                                        error = ?error,
                                                        "work reconciler: claim clear marker write failed"
                                                    ),
                                                }
                                            }
                                            Err(error) => tracing::warn!(
                                                claim_id = %claim.claim_id,
                                                error = ?error,
                                                "work reconciler: claim clear retry failed"
                                            ),
                                        }
                                    }
                                    None => skipped_arms += 1,
                                }
                            }
                        }
                        ClaimState::Landed | ClaimState::Released => {}
                    }
                }
            }
            Err(error) => {
                tracing::warn!(
                    project = %project.project_id,
                    error = ?error,
                    "work reconciler: claim read failed"
                );
            }
        }

        match pass_tracker(state, &project, &mut tracker_cache).await {
            Some(tracker) => collect_labels(state, &project, tracker.as_ref(), &mut report).await,
            None => skipped_arms += 1,
        }
        refresh_stale_linked_items(state, &project, &mut report).await;

        // The warn-visible skip accounting (denkhaus/work#2167): a dark
        // pass names the forge work it deferred instead of skipping in
        // silence. The store-side releases, lands and stuck-window
        // heals above ran regardless and are never part of this count.
        if skipped_arms > 0 {
            tracing::warn!(
                project = %project.project_id,
                skipped_arms,
                "work reconciler: tracker unavailable this pass; tracker-dependent arms \
                 skipped (store-side claim arms ran regardless)"
            );
            report.tracker_gated_skips += skipped_arms;
        }
    }
    report
}

/// The pass's tracker resolution state (denkhaus/work#2167): the forge
/// resolves at most once per pass — the first tracker-dependent arm
/// that needs it resolves, every later arm reuses the answer, and a
/// FAILED resolution is the cached answer too, so a dark forge costs
/// one attempt and no arm re-asks. (The mint itself is already
/// amortized: the per-scope token source cache, work#1384, serves a
/// warm token until near expiry.)
enum PassTracker {
    /// No arm has needed the forge yet this pass.
    Unneeded,
    /// The forge, resolved for the pass.
    Forge(Arc<dyn TrackerProvider>),
    /// The resolution failed: unavailable for the whole pass; the
    /// tracker-dependent arms count their skips against the report.
    Dark,
}

/// Resolve (or recall) the pass's tracker: `None` means the forge is
/// unavailable this pass; the caller counts its skipped arm on the
/// report.
async fn pass_tracker(
    state: &AppState,
    project: &fabro_work::WorkProject,
    cache: &mut PassTracker,
) -> Option<Arc<dyn TrackerProvider>> {
    match cache {
        PassTracker::Unneeded => {}
        PassTracker::Forge(tracker) => return Some(Arc::clone(tracker)),
        PassTracker::Dark => return None,
    }
    match state.work_tracker_for_project(project).await {
        Ok(tracker) => {
            *cache = PassTracker::Forge(Arc::clone(&tracker));
            Some(tracker)
        }
        Err(error) => {
            tracing::warn!(
                project = %project.project_id,
                error = ?error,
                "work reconciler: tracker unavailable; store-side claim arms still run"
            );
            *cache = PassTracker::Dark;
            None
        }
    }
}

/// How many stale linked-item mirror rows one pass refreshes at most
/// (denkhaus/work#2130): the arm is proportional to staleness — a fresh
/// row costs nothing — but a restart after a long mirror drought must
/// not spend the whole forge budget on one pass.
const STALE_MIRROR_BATCH: usize = 64;

/// The stale-mirror arm (denkhaus/work#2130): the deletion verdict
/// reads a linked item through the materialized view and marks the
/// verdict stale when the row's fetch age passed the door's freshness
/// threshold. Before this arm the row waited for the next mirror
/// refresh (at most hourly) — a deploy recreate served a stale echo
/// for the better part of an hour. Every pass now refreshes the
/// project's stale linked rows through the forge (bounded by
/// [`STALE_MIRROR_BATCH`], fail-open: a failed refresh retries next
/// pass), so the stale flag clears within one reconciler pass.
async fn refresh_stale_linked_items(
    state: &AppState,
    project: &fabro_work::WorkProject,
    report: &mut ReconcileReport,
) {
    let items = match state
        .work_store()
        .distinct_linked_items(&project.project_id)
        .await
    {
        Ok(items) => items,
        Err(error) => {
            tracing::warn!(
                project = %project.project_id,
                error = ?error,
                "work reconciler: linked item read failed; the mirror refresh holds this pass"
            );
            return;
        }
    };
    if items.is_empty() {
        return;
    }
    let tracker = match state.materialized_work_tracker(project).await {
        Ok(tracker) => tracker,
        Err(error) => {
            tracing::warn!(
                project = %project.project_id,
                error = ?error,
                "work reconciler: tracker unavailable for the mirror refresh"
            );
            return;
        }
    };
    let now_ms = Utc::now().timestamp_millis();
    let mut refreshed = 0;
    for item_key in items {
        if refreshed >= STALE_MIRROR_BATCH {
            break;
        }
        let stale = match state
            .stores
            .work_item_views
            .get(&project.project_id, &item_key)
            .await
        {
            Ok(Some(row)) => super::handler::deletion::linked_state_stale(
                Some(row.fetched_at.timestamp_millis()),
                now_ms,
            ),
            // No row at all: an honest absence, not a stale one — the
            // deletion verdict's own rule. Leave it to the read path's
            // on-demand materialization.
            Ok(None) => false,
            Err(error) => {
                tracing::warn!(
                    project = %project.project_id,
                    item = %item_key,
                    error = ?error,
                    "work reconciler: mirror row read failed"
                );
                continue;
            }
        };
        if !stale {
            continue;
        }
        match tracker.refresh(project, &item_key).await {
            Ok(()) => refreshed += 1,
            Err(error) => tracing::warn!(
                project = %project.project_id,
                item = %item_key,
                error = ?error,
                "work reconciler: stale mirror refresh failed; retried next pass"
            ),
        }
    }
    report.mirror_refreshed += refreshed;
}

/// Label GC per project (denkhaus/work#1857): the collection runs when a
/// clear was recorded since the last successful one (a label may have
/// lost its last issue), otherwise at most once an interval. A project
/// with no live claim and no recorded clear never reaches the forge. A
/// failed collection retries after the short retry window.
async fn collect_labels(
    state: &AppState,
    project: &fabro_work::WorkProject,
    tracker: &dyn TrackerProvider,
    report: &mut ReconcileReport,
) {
    let due = match state
        .work_store()
        .latest_label_cleared(&project.project_id)
        .await
    {
        // A failed read degrades to "no clear recorded": the periodic
        // collection still runs, the pass holds.
        Ok(latest_clear) => {
            state
                .work_label_gc
                .is_due(&project.project_id, Utc::now(), latest_clear)
        }
        Err(error) => {
            tracing::warn!(
                project = %project.project_id,
                error = ?error,
                "work reconciler: clear marker read failed; label gc falls back to its interval"
            );
            state
                .work_label_gc
                .is_due(&project.project_id, Utc::now(), None)
        }
    };
    if !due {
        return;
    }
    // The start, not the end: a clear recorded while the collection runs
    // counts as "since" and triggers the next one.
    let started = Utc::now();
    match tracker.gc_claim_labels(project).await {
        Ok(removed) => {
            state
                .work_label_gc
                .record_success(&project.project_id, started);
            report.labels_gc += removed;
        }
        Err(error) => {
            state
                .work_label_gc
                .record_failure(&project.project_id, started);
            tracing::warn!(
                project = %project.project_id,
                error = ?error,
                "work reconciler: label gc failed"
            );
        }
    }
}

/// Apply due outbox jobs; failures reschedule with linear backoff.
async fn drain_outbox(
    state: &AppState,
    project: &fabro_work::WorkProject,
    tracker: &dyn TrackerProvider,
) -> usize {
    let mut applied = 0;
    let Ok(due) = state.work_store().due(Utc::now(), OUTBOX_BATCH).await else {
        return applied;
    };
    for entry in due {
        // The DB is the authority, not the enqueue-time payload snapshot:
        // grant payloads carry item_key, transition payloads do not (only
        // claim_id + state) — both shapes heal from the claim row, whose
        // CURRENT state names the tracker op. Fabro-ba22: the payload-only
        // dispatch dropped transition entries as "unknown" because they
        // lack item_key.
        let claim_id = entry
            .payload
            .get("claim_id")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .to_string();
        // Which forge fact the job proved rides beside the outcome:
        // the completion writes it onto the claim row.
        let (outcome, marker) = match entry.kind.as_str() {
            "claim.projected" | "claim.cleared" if !claim_id.is_empty() => {
                match state.work_store().claim(&claim_id).await {
                    // The row already carries the fact this job was to
                    // prove (a write-through door or an earlier entry
                    // applied it, denkhaus/work#1857): complete without
                    // asking the forge. An entry predates any marker
                    // written for its own claim state, so the marker
                    // outranks it.
                    Ok(Some(claim))
                        if matches!(claim.state, ClaimState::Granted | ClaimState::Active)
                            && claim.label_projected_at.is_some() =>
                    {
                        (Ok(()), Some(ProjectionMarker::LabelProjected))
                    }
                    Ok(Some(claim))
                        if matches!(claim.state, ClaimState::Granted | ClaimState::Active) =>
                    {
                        (
                            tracker
                                .project_claim(project, &claim.item_key, &claim.run_id.to_string())
                                .await,
                            Some(ProjectionMarker::LabelProjected),
                        )
                    }
                    Ok(Some(claim)) if claim.label_cleared_at.is_some() => {
                        // Already cleared by an earlier entry or door.
                        (Ok(()), Some(ProjectionMarker::LabelCleared))
                    }
                    Ok(Some(claim)) => {
                        // awaiting_merge / landed / released: the label
                        // must not outlive the claim.
                        (
                            tracker
                                .clear_claim(project, &claim.item_key, &claim.run_id.to_string())
                                .await,
                            Some(ProjectionMarker::LabelCleared),
                        )
                    }
                    // Claim row gone: nothing to project — label GC owns
                    // the tracker side. Complete.
                    Ok(None) => (Ok(()), None),
                    Err(error) => (Err(anyhow::anyhow!(error)), None),
                }
            }
            // The run-end observation filing arm is GONE (ADR-0039: the
            // hook stripped before any next window; the adjudicator
            // owns filing). Entries of its kind still queued in a
            // production database complete through the unknown-kind
            // arm below, with a warning.
            other => {
                tracing::warn!(
                    kind = other,
                    "work reconciler: unknown outbox kind; completing"
                );
                (Ok(()), None)
            }
        };
        match outcome {
            Ok(()) => {
                if state.work_store().complete(&entry.id, marker).await.is_ok() {
                    applied += 1;
                }
            }
            Err(error) => {
                let retry_at = Utc::now() + Duration::seconds((entry.attempts + 1) * 60);
                // The full chain, not the outermost context: a nested
                // failure must name its cause in the outbox's durable
                // health view.
                let chain = error
                    .chain()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(": ");
                if let Err(fail_error) = state.work_store().fail(&entry.id, &chain, retry_at).await
                {
                    tracing::warn!(error = ?fail_error, "work reconciler: outbox fail bookkeeping");
                }
            }
        }
    }
    applied
}

/// The publish-strand arm (denkhaus/work#1952): every pass, the runs
/// whose branch publish is stranded — a terminal success whose latest
/// publish outcome is a failure, and the runs the sweep's breaker
/// parked — are offered to [`super::run_publish::redrive_stranded_run`],
/// run_publish's own machinery. The forge read bounds every pass to the
/// sweep's cadence; the arm owns the cadence and the report, and the
/// strand naming (the `run.notice` record per episode) lands in the
/// machinery beside the push it complements.
async fn reconcile_run_publish(state: &AppState, report: &mut ReconcileReport) {
    let candidates = match state
        .stores
        .run_summaries
        .list_run_publish_stranded_run_ids(PUBLISH_STRAND_BATCH, PUBLISH_SWEEP_SOURCE)
        .await
    {
        Ok(candidates) => candidates,
        Err(error) => {
            tracing::warn!(
                error = ?error,
                "work reconciler: publish strand read failed"
            );
            return;
        }
    };
    report.publish_stranded = candidates.len();
    for run_id in candidates {
        match super::run_publish::redrive_stranded_run(state, run_id).await {
            Ok(super::run_publish::PublishRedrive::Published { restored }) => {
                report.publishes_redriven += 1;
                if restored {
                    report.publishes_resumed += 1;
                }
            }
            Ok(super::run_publish::PublishRedrive::Parked) => report.publishes_parked += 1,
            Ok(super::run_publish::PublishRedrive::Idle) => {}
            Err(error) => tracing::warn!(
                run_id = %run_id,
                error = ?error,
                "work reconciler: publish re-drive failed"
            ),
        }
    }
}

/// Run-status truth for a live claim: terminal runs move to
/// `awaiting_merge` (PR) or release (no PR); a missing run releases after
/// the grace window. The soft-stop park door (denkhaus/work#2091) sits
/// before the terminal check: a `blocked(soft_stop)` park's claim
/// releases back to the queue so the next lap can grant it — the park
/// record stays for the human disposition. The no-PR decision reads the
/// acceptance fold ([`fabro_work::acceptance_fold`], denkhaus/work#1555): the
/// refused arm (`merge_refused`) releases, and `closed_unlanded` — an item the
/// tracker closed while this claim still holds — releases as the stuck
/// window's healing. Every other fold state holds, and the claim-hold
/// seam ([`fabro_work::hold_reason`], denkhaus/work#1457) names WHY
/// (the park pin included, ADR-0045 P1) — except the failed family
/// (denkhaus/work#1620): a terminal-failed run with no verdict never
/// enters the adjudicator's queue, so the hold seam releases it
/// pre-verdict. That status arm is the hold seam's alone (the fold is
/// item-level and status-blind); the refused verdict stays the one
/// release both name — the hold seam releases exactly the fold's
/// refused arm. The orphan grace above
/// stays OUTSIDE the fold by design — a gone run record is not an
/// acceptance row (the hold seam's module doc carries the same note).
/// The bench-roundtrip sweep (denkhaus/work#2023): every filing a
/// bench-originated run left in the registry closes once its run is
/// terminal — pass or fail, an aborted probe's roundtrip item is
/// production debris no more. The run's own `bench` label is
/// re-verified here before any close (the create door records
/// conservatively when it cannot read the projection), a row whose run
/// turned out NOT to be bench-originated is dismissed without a close,
/// and a run whose record is confirmed gone is swept as an orphan — the
/// item stays open with nothing left to wait for. A projection read
/// FAILURE is not a missing record (denkhaus/work#2133): it holds the
/// row for the next pass, like a tracker failure — only a confirmed
/// absence sweeps. Idempotent and retried
/// every pass: a tracker failure holds the row for the next one.
/// One filed row's sweep disposition, decided off the run's projection
/// read (denkhaus/work#2133): a read ERROR holds the row for the next
/// pass — the create door's conservative record resolves only once the
/// read answers — while a CONFIRMED-missing record (Ok(None)) is the
/// orphan verdict that sweeps.
#[derive(Debug, PartialEq, Eq)]
enum BenchFiledDisposition {
    /// A terminal bench run, a verifiably non-bench run, or a
    /// confirmed-missing run record — the row sweeps.
    Sweep,
    /// A live bench run, or a projection read failure — the row waits
    /// for the next pass.
    Hold,
}

fn bench_filed_disposition(
    projection_read: Result<Option<Arc<fabro_types::RunProjection>>, anyhow::Error>,
) -> BenchFiledDisposition {
    match projection_read {
        Ok(Some(projection)) => match (
            projection.status.is_terminal(),
            projection
                .spec
                .labels
                .contains_key(fabro_types::BENCH_ORIGIN_LABEL_KEY),
        ) {
            (true, _) | (_, false) => BenchFiledDisposition::Sweep,
            (false, true) => BenchFiledDisposition::Hold,
        },
        // No run record answers: the run is gone, the item is orphaned
        // debris — sweep it now.
        Ok(None) => BenchFiledDisposition::Sweep,
        // A read failure is not a missing record: hold the row for the
        // next pass, like the tracker-failure arms.
        Err(_) => BenchFiledDisposition::Hold,
    }
}

async fn sweep_bench_filed_items(
    state: &AppState,
    project: &fabro_work::WorkProject,
    tracker: &dyn fabro_work::TrackerProvider,
) -> usize {
    let rows = match state
        .work_store()
        .unswept_run_filed_items(&project.project_id)
        .await
    {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(
                project_id = %project.project_id,
                error = ?error,
                "work reconciler: bench filing worklist read failed"
            );
            return 0;
        }
    };
    let mut closed = 0;
    for row in rows {
        // The run's live state decides: terminal (or gone) bench runs
        // sweep, live bench runs wait, and a row whose run is verifiably
        // NOT bench-originated is dismissed — the conservative create
        // record resolved, never a production item closed.
        // A projection read ERROR holds the row for the next pass
        // (denkhaus/work#2133): the create door's conservative record
        // resolves only once the read says so — only a CONFIRMED-missing
        // record (Ok(None)) is the orphan verdict that sweeps.
        let projection_read = super::run_records::projection(state, row.run_id).await;
        if let Err(error) = &projection_read {
            tracing::warn!(
                item_key = %row.item_key,
                run_id = %row.run_id,
                error = ?error,
                "work reconciler: bench filing projection read failed; held for the next pass"
            );
        }
        let sweep_now = bench_filed_disposition(projection_read) == BenchFiledDisposition::Sweep;
        if !sweep_now {
            continue;
        }
        let reason = format!(
            "bench roundtrip cleanup (denkhaus/work#2023): bench run {} ended",
            row.run_id
        );
        let mut settled = true;
        match tracker.get(project, &row.item_key).await {
            Ok(Some(item)) if item.state == "open" => {
                match tracker.close(project, &row.item_key, &reason).await {
                    Ok(()) => closed += 1,
                    Err(error) => {
                        tracing::warn!(
                            item_key = %row.item_key,
                            run_id = %row.run_id,
                            error = ?error,
                            "work reconciler: bench roundtrip close failed; retried next pass"
                        );
                        settled = false;
                    }
                }
            }
            // Already closed (the probe's own green close) or gone from
            // the tracker: nothing to close, the row just settles.
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(
                    item_key = %row.item_key,
                    run_id = %row.run_id,
                    error = ?error,
                    "work reconciler: bench roundtrip item read failed; retried next pass"
                );
                settled = false;
            }
        }
        if settled {
            if let Err(error) = state
                .work_store()
                .mark_run_filed_swept(&row.project_id, &row.item_key, &row.run_id, Utc::now())
                .await
            {
                tracing::warn!(
                    item_key = %row.item_key,
                    run_id = %row.run_id,
                    error = ?error,
                    "work reconciler: bench roundtrip sweep marker write failed"
                );
            }
        }
    }
    closed
}

/// The lane-backpressure escalation (denkhaus/work#2141): an
/// `awaiting_merge` claim that has held past
/// [`fabro_work::AWAITING_MERGE_ESCALATION_AFTER`] names the stall on the
/// blocking run's stream as ONE `run.notice` record per episode — the
/// operator-visible escalation instead of a lane that blocks every grant
/// in silence. The episode is the span since the claim entered
/// `awaiting_merge` (read off the claim's transition history); repeat
/// sweeps answer from the claim-side idempotency marker
/// (denkhaus/work#2145), never by re-scanning filed records. The lane
/// stays blocked either way — the record only makes the block visible;
/// landing or releasing the claim is what frees the lane.
async fn escalate_awaiting_merge_stall(state: &AppState, claim: &fabro_work::WorkClaim) -> bool {
    let entered_at = match state.work_store().events(&claim.claim_id).await {
        Ok(events) => events
            .iter()
            .rev()
            .find(|event| event.to_state == ClaimState::AwaitingMerge)
            .map(|event| event.at),
        Err(error) => {
            tracing::warn!(
                claim_id = %claim.claim_id,
                error = ?error,
                "work reconciler: claim event read failed; the stall escalation holds"
            );
            return false;
        }
    };
    let Some(entered_at) = entered_at else {
        // No awaiting-merge transition on record: nothing to measure.
        return false;
    };
    if entered_at > Utc::now() - fabro_work::AWAITING_MERGE_ESCALATION_AFTER {
        return false;
    }
    if claim.merge_stall_escalated_at.is_some() {
        // The episode is already named (denkhaus/work#2145): the claim row
        // carries the escalation marker, so the sweep does not re-file and
        // does not query the run's filed records to learn it.
        return false;
    }
    let pr = claim
        .pr_url
        .as_deref()
        .map(|url| format!("; pull request {url}"))
        .unwrap_or_default();
    let notice = PlatformRecord::RunNotice(RunNoticeRecord {
        level:   RunNoticeLevel::Warn,
        code:    RunNoticeCode::AwaitingMergeStalled.to_string(),
        message: format!(
            "lane backpressure escalation: claim {} on {} (run {}) has awaited its merge \
             since {} — past the {}-hour bound; the lane's grants stay blocked until the \
             merge lands or the claim is released{pr}",
            claim.claim_id,
            claim.item_key,
            claim.run_id,
            entered_at.to_rfc3339(),
            fabro_work::AWAITING_MERGE_ESCALATION_AFTER.num_hours(),
        ),
    });
    match super::run_records::append(state, claim.run_id, notice).await {
        Ok(_stored) => {
            // The claim-side idempotency marker (denkhaus/work#2145): write
            // it only after the notice is on the record — if this write
            // fails, the next pass re-files one notice (the record-side
            // dedup is gone by design), the safe direction of the race.
            if let Err(error) = state
                .work_store()
                .mark_merge_stall_escalated(&claim.claim_id)
                .await
            {
                tracing::warn!(
                    claim_id = %claim.claim_id,
                    run_id = %claim.run_id,
                    error = ?error,
                    "work reconciler: the stall escalation marker write failed; the next pass \
                     may re-file the notice"
                );
            }
            true
        }
        Err(error) => {
            tracing::warn!(
                claim_id = %claim.claim_id,
                run_id = %claim.run_id,
                error = ?error,
                "work reconciler: the stall escalation notice could not be appended"
            );
            false
        }
    }
}

/// The reconciler's ONE disposition per acceptance state
/// (denkhaus/work#2168 clause 3): every fold state names exactly one
/// action — the release reasons included — and BOTH claim arms consume
/// this table, so the arms and the totality test cannot drift. The
/// match is exhaustive with no wildcard: a new
/// [`fabro_work::AcceptanceState`] variant breaks the build here
/// instead of falling through an arm unnamed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReconcilerDisposition {
    /// Release the claim with the named reason — the fold's release
    /// arms (`merge_refused`, `closed_unlanded`, the work#1555
    /// contract).
    Release(&'static str),
    /// Land the claim (denkhaus/work#2071): the integration evidence
    /// is recorded (`closable_landed`) and no closing pass consumed
    /// it.
    Land,
    /// The closing pass's input (`verified_awaiting_close`,
    /// denkhaus/work#1968): the reconciler only keeps the stall
    /// visible; the close lands the chain.
    CloseInput,
    /// No reconciler action: the state's own owner acts — the
    /// adjudicator for the waiting verdicts, the merger for
    /// `waiting_for_closable`, the pool for the no-claim states, and
    /// `landed_closed` is done.
    None,
}

/// The disposition table over all nine acceptance states.
pub(crate) fn reconciler_disposition(fold: fabro_work::AcceptanceState) -> ReconcilerDisposition {
    use fabro_work::AcceptanceState;

    match fold {
        AcceptanceState::MergeRefused => {
            ReconcilerDisposition::Release("merge refused: the adjudicator rejected the run")
        }
        AcceptanceState::ClosedUnlanded => ReconcilerDisposition::Release(
            "item closed: healing the claim hold the close left behind",
        ),
        AcceptanceState::ClosableLanded => ReconcilerDisposition::Land,
        AcceptanceState::VerifiedAwaitingClose => ReconcilerDisposition::CloseInput,
        AcceptanceState::WaitingForClosable
        | AcceptanceState::WaitingForMergeVerdict
        | AcceptanceState::NoClaimOpenItem
        | AcceptanceState::NoClaimClosedItem
        | AcceptanceState::LandedClosed => ReconcilerDisposition::None,
    }
}

async fn reconcile_run_state(
    state: &AppState,
    project: &fabro_work::WorkProject,
    claim: &fabro_work::WorkClaim,
    verdicts: (
        &HashMap<fabro_types::RunId, fabro_types::OrchestrationVerdict>,
        &HashMap<fabro_types::RunId, fabro_types::OrchestrationVerdict>,
    ),
    report: &mut ReconcileReport,
) {
    let Some(projection) = super::run_records::projection(state, claim.run_id)
        .await
        .ok()
        .flatten()
    else {
        // A run the store cannot serve: release after the grace window.
        if claim.updated_at < Utc::now() - ORPHAN_GRACE
            && state
                .work_store()
                .release(&claim.claim_id, "orphan: run record gone")
                .await
                .is_ok()
        {
            report.orphans_released += 1;
        }
        return;
    };
    // The soft-stop park door (denkhaus/work#2091): a run parked
    // `blocked(soft_stop)` on the first strike (work#1995) is
    // NON-terminal, so without this arm its claim pins through ordinary
    // uniqueness while nothing re-enters it — the adjudication queue is
    // terminal-only (work#2072) and the run end is claim-blind
    // (work#1774), so the park detail's "next run re-enters" had no
    // door and the item stalled until a manual `fabro work release`.
    // The RECONCILER owns the door: the parked run's claim releases
    // back to the queue (the park record stays for the human
    // disposition — retry, archive, or fix-forward); the claim is never
    // the casualty. A parked run carrying a pull request KEEPS its
    // claim (denkhaus/work#2147, the carve-out against the item's
    // blanket "never holds a claim"): the open PR is live integration
    // evidence the merge ladder still owes a verdict for — the terminal
    // arm below needs the claim to move it to `awaiting_merge`, and the
    // merger sweeps it from there. Releasing it would strand the PR
    // verdict-less with no claim to land it through. The release arm's
    // mechanism note (work#2147): the release happens HERE, on the
    // reconciler's next pass after the park — not "as part of parking"
    // (the hold seam only pins; work#1995's park and work#2091's door
    // are two steps).
    if projection.pull_request.is_none()
        && matches!(projection.status, fabro_types::RunStatus::Blocked {
            blocked_reason: fabro_types::BlockedReason::SoftStop,
        })
    {
        release_verdict(
            state,
            claim,
            "run parked soft_stop: freeing the item for the next lap",
            report,
        )
        .await;
        return;
    }
    // The refused release outranks the park (denkhaus/work#2225): the
    // adjudication queue admits FINISHED parks (work#2155 — parked,
    // soft_stop, owner_pending), so the adjudicator can refuse a run
    // that is NOT terminal. A park nothing re-enters but the operator
    // once held that claim forever against a settled judgment: the
    // refusal says this lap will not deliver, so the claim releases and
    // the OPEN item returns to the queue re-claimable (the 2026-12-13
    // live burn on work#1648: the claim sat `granted` 1 h 40 past a
    // 14:35 refusal while re-serve laps burned adjudication on the same
    // item). The verdict guard keeps every OTHER park shape pinned —
    // no verdict, `enabled`, `verified` — the operator's park
    // disposition stays their releaser (work#2168's boundary, held).
    // The fold keeps its own ordering: integration evidence (a
    // `closable` enabled verdict, an observed-merged PR) outranks the
    // refusal and falls through to the ordinary routing below, so a
    // claim the merge ladder still owes a verdict for never releases
    // here. Terminal runs keep the full ladder below — this arm is the
    // finished parks' only verdict door.
    if projection.status.is_finished_park()
        && verdicts.0.get(&claim.run_id).copied()
            == Some(fabro_types::OrchestrationVerdict::Refused)
    {
        let fold = match super::acceptance::live_claim_fold(
            state,
            claim,
            verdicts,
            Some(projection.as_ref()),
        )
        .await
        {
            Ok(fold) => fold,
            Err(error) => {
                tracing::warn!(
                    claim_id = %claim.claim_id,
                    error = ?error,
                    "work reconciler: acceptance fold read failed; claim holds"
                );
                return;
            }
        };
        if let ReconcilerDisposition::Release(reason) = reconciler_disposition(fold) {
            release_verdict(state, claim, reason, report).await;
            return;
        }
    }
    if !projection.status.is_terminal() {
        return;
    }
    // The acceptance fold FIRST (denkhaus/work#2168 clause 1): the
    // fold's release arms fire in THIS pass, whatever pull request the
    // projection carries. Reading them only after the awaiting-merge
    // routing deferred every refused release to a second pass through
    // the awaiting-merge arm — a releaser that needs the next pass
    // never fires when the pass cadence breaks (the per-project tracker
    // gate skips whole passes; the 2026-12-10 pileup held claims ~36 h
    // past their verdicts). `merge_refused` and `closed_unlanded`
    // release (the work#1555 contract); every other state keeps the
    // routing below.
    let fold =
        match super::acceptance::live_claim_fold(state, claim, verdicts, Some(projection.as_ref()))
            .await
        {
            Ok(fold) => fold,
            Err(error) => {
                tracing::warn!(
                    claim_id = %claim.claim_id,
                    error = ?error,
                    "work reconciler: acceptance fold read failed; claim holds"
                );
                return;
            }
        };
    if let ReconcilerDisposition::Release(reason) = reconciler_disposition(fold) {
        release_verdict(state, claim, reason, report).await;
        return;
    }
    let pr_url = projection
        .pull_request
        .as_ref()
        .map(fabro_types::PullRequestLink::html_url);
    let _ = project;
    if let Some(pr_url) = pr_url {
        if state
            .work_store()
            .await_merge(&claim.claim_id, &pr_url)
            .await
            .is_ok()
        {
            report.terminal_moved += 1;
        }
        return;
    }
    // A terminal run WITHOUT a pull request: the fold's release arms
    // already fired above; the hold seam names the hold, and the failed
    // family (denkhaus/work#1620) releases pre-verdict.
    if let Some(reason) = fabro_work::hold_reason(
        claim,
        projection.status,
        verdicts.0.get(&claim.run_id).copied(),
    ) {
        tracing::debug!(
            claim_id = %claim.claim_id,
            run_id = %claim.run_id,
            acceptance = %fold,
            hold = %reason,
            "work reconciler: terminal run without a pull request holds its claim"
        );
    } else {
        // work#1620: `None` names whichever release fired — the failed
        // family's pre-verdict release (no verdict yet, the run never
        // reaches the adjudicator) or the refused verdict (the hold
        // seam is fold-blind: integration evidence can land the row in
        // `closable_landed` while the raw refusal still releases).
        let reason = if fabro_work::failed_pre_verdict(
            projection.status,
            verdicts.0.get(&claim.run_id).copied(),
        ) {
            "run failed pre-verdict"
        } else {
            "merge refused: the adjudicator rejected the run"
        };
        release_verdict(state, claim, reason, report).await;
    }
}

/// The last live closed-item check per claim id (denkhaus/work#2153):
/// the reconciler's only per-claim state, process-local like the label
/// schedule. A restart forgets it; the claim's `granted_at` is the
/// fallback reference, so a claim is never re-read sooner than the
/// interval allows.
fn closed_item_checks() -> &'static Mutex<HashMap<String, DateTime<Utc>>> {
    static CHECKS: std::sync::OnceLock<Mutex<HashMap<String, DateTime<Utc>>>> =
        std::sync::OnceLock::new();
    CHECKS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Whether the claim's closed-item check is due at `now`: the interval
/// since its last check, or since the grant when none is recorded (the
/// claim pool read the item live right before the grant).
fn closed_item_check_due(claim: &fabro_work::WorkClaim, now: DateTime<Utc>) -> bool {
    let reference = closed_item_checks()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&claim.claim_id)
        .copied()
        .unwrap_or(claim.granted_at);
    now >= reference + CLOSED_ITEM_CHECK_INTERVAL
}

/// The closed-item release (denkhaus/work#2153): a granted or active
/// claim whose item the tracker CLOSED releases without an operator.
/// The incident: the claim pool granted an item a foreign close had
/// left `open` in the view, the planner found the work landed, parked,
/// and the parked run's claim pinned the closed item. The state is read
/// LIVE through the tracker port — the materialized view cannot see a
/// foreign close, and this fold's own stuck-window arm reads the view.
/// A failed read holds the claim and reschedules: one call per
/// interval, never one per pass through a quota window. Returns whether
/// the claim was released (the caller skips the rest of its pass).
async fn release_if_closed_at_tracker(
    state: &AppState,
    project: &fabro_work::WorkProject,
    tracker: &dyn TrackerProvider,
    claim: &fabro_work::WorkClaim,
    report: &mut ReconcileReport,
) -> bool {
    let now = Utc::now();
    if !closed_item_check_due(claim, now) {
        return false;
    }
    closed_item_checks()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(claim.claim_id.clone(), now);
    let closed = match tracker.get_live(project, &claim.item_key).await {
        Ok(Some(item)) => item.state == "closed",
        Ok(None) => false,
        Err(error) => {
            tracing::warn!(
                claim_id = %claim.claim_id,
                item_key = %claim.item_key,
                error = ?error,
                "work reconciler: live item read failed; the closed-item check retries next interval"
            );
            false
        }
    };
    if !closed {
        return false;
    }
    tracing::warn!(
        claim_id = %claim.claim_id,
        run_id = %claim.run_id,
        item_key = %claim.item_key,
        "work reconciler: the tracker closed a claimed item; releasing the claim (work#2153)"
    );
    let released_before = report.orphans_released;
    release_verdict(
        state,
        claim,
        "item closed: releasing the claim the tracker's close left behind (work#2153)",
        report,
    )
    .await;
    if report.orphans_released > released_before {
        report.closed_claims_released += 1;
        true
    } else {
        false
    }
}

/// The refused / stuck-window release, shared by the fold's release
/// arms: release the claim with the named reason and count it.
async fn release_verdict(
    state: &AppState,
    claim: &fabro_work::WorkClaim,
    reason: &str,
    report: &mut ReconcileReport,
) {
    match state.work_store().release(&claim.claim_id, reason).await {
        Ok(_released) => report.orphans_released += 1,
        Err(error) => tracing::warn!(
            claim_id = %claim.claim_id,
            error = ?error,
            "work reconciler: fold release failed"
        ),
    }
}

/// The run's latest verdict on the `merge` field, when one exists (the
/// same fold the queue reads). Shared with the claim pool's hold arm
/// (`claim_next`, denkhaus/work#1457) so every consumer folds the same
/// way.
pub(crate) async fn merge_verdict_of_run(
    state: &AppState,
    run_id: fabro_types::RunId,
) -> Option<fabro_types::OrchestrationVerdict> {
    state
        .stores
        .run_summaries
        .platform_records()
        .latest_verdict_of_run(fabro_types::OrchestrationField::Merge, &run_id)
        .await
        .ok()
        .flatten()
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use async_trait::async_trait;
    use chrono::{DateTime, Duration, Utc};
    use fabro_store::platform_records::{PlatformRecordKind, StoredPlatformRecord};
    use fabro_work::{WorkItem, WorkItemDraft, WorkItemFilter, WorkProject};
    use tokio::sync::Mutex;

    use super::*;
    use crate::server::AppState;
    use crate::test_support::TestAppStateBuilder;

    /// The publish-strand fixtures build on a host git helper: the
    /// arrangement is synchronous on purpose, the code under test uses
    /// tokio (the `run_publish` tests' precedent).
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture arrangement; the code under test uses tokio"
    )]
    fn fixture_git(dir: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.test")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.test")
            .output()
            .expect("git runs");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    /// A bare origin repository at `dir/origin.git`, its path.
    fn bare_origin(dir: &Path) -> PathBuf {
        let origin = dir.join("origin.git");
        fixture_git(dir, &["init", "--bare", "-q", &origin.to_string_lossy()]);
        origin
    }

    /// A pre-receive hook that rejects every push with `message`.
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture arrangement; the code under test uses tokio"
    )]
    fn rejecting_hook(origin: &Path, message: &str) {
        std::fs::write(
            origin.join("hooks").join("pre-receive"),
            format!("#!/bin/sh\necho '{message}' >&2\nexit 1\n"),
        )
        .expect("hook written");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(
                origin.join("hooks").join("pre-receive"),
                std::fs::Permissions::from_mode(0o755),
            )
            .expect("hook made executable");
        }
    }

    /// The origin branch's head as the origin stores it (the assertion
    /// reads the bare repo directly).
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture arrangement; the code under test uses tokio"
    )]
    fn origin_head(origin: &Path, run_branch: &str) -> Option<String> {
        let output = std::process::Command::new("git")
            .arg("--git-dir")
            .arg(origin)
            .args([
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/{run_branch}"),
            ])
            .output()
            .expect("git runs");
        if !output.status.success() {
            return None;
        }
        Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    /// Delete the origin's branch ref (the re-strand fixture: the forge
    /// loses the branch again after a healed episode).
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture arrangement; the code under test uses tokio"
    )]
    fn delete_origin_branch(origin: &Path, run_branch: &str) {
        let output = std::process::Command::new("git")
            .arg("--git-dir")
            .arg(origin)
            .args(["update-ref", "-d", &format!("refs/heads/{run_branch}")])
            .output()
            .expect("git runs");
        assert!(
            output.status.success(),
            "branch delete failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[derive(Default)]
    struct ScriptedTracker {
        claims:                  Mutex<Vec<(String, String)>>,
        cleared:                 Mutex<Vec<(String, String)>>,
        closed:                  Mutex<Vec<String>>,
        /// When set, the next project_claim call fails once (retry pin).
        fail_project_claim_once: std::sync::atomic::AtomicBool,
        /// How many label-GC passes the tracker saw.
        gc_runs:                 std::sync::atomic::AtomicUsize,
        /// Items the forge serves on `get` (the mirror-refresh arm's
        /// replies, denkhaus/work#2130).
        served_items:            Mutex<Vec<WorkItem>>,
        /// The item keys `get` was asked for.
        gets:                    Mutex<Vec<String>>,
    }

    impl ScriptedTracker {
        /// Serve one item on `get` (the bench-roundtrip sweep's read-back
        /// fixture) in the given state.
        async fn serve(&self, item_key: &str, state: &str) {
            self.served_items.lock().await.push(WorkItem {
                item_key:   item_key.to_string(),
                title:      format!("probe roundtrip {item_key}"),
                body:       String::new(),
                state:      state.to_string(),
                labels:     Vec::new(),
                priority:   2,
                url:        String::new(),
                updated_at: None,
                created_at: None,
                closed_at:  None,
            });
        }
    }

    #[async_trait]
    impl fabro_work::TrackerProvider for ScriptedTracker {
        async fn list(
            &self,
            _project: &WorkProject,
            _filter: WorkItemFilter,
        ) -> anyhow::Result<Vec<WorkItem>> {
            Ok(Vec::new())
        }

        async fn get(
            &self,
            _project: &WorkProject,
            item_key: &str,
        ) -> anyhow::Result<Option<WorkItem>> {
            self.gets.lock().await.push(item_key.to_string());
            let items = self.served_items.lock().await;
            Ok(items.iter().find(|item| item.item_key == item_key).cloned())
        }

        async fn create(
            &self,
            _project: &WorkProject,
            _draft: WorkItemDraft,
        ) -> anyhow::Result<WorkItem> {
            anyhow::bail!("not needed")
        }

        async fn update(
            &self,
            _project: &WorkProject,
            _item_key: &str,
            _title: Option<&str>,
            _body: Option<&str>,
        ) -> anyhow::Result<WorkItem> {
            anyhow::bail!("not needed")
        }

        async fn close(
            &self,
            _project: &WorkProject,
            item_key: &str,
            _reason: &str,
        ) -> anyhow::Result<()> {
            self.closed.lock().await.push(item_key.to_string());
            Ok(())
        }

        async fn comment(
            &self,
            _project: &WorkProject,
            _item_key: &str,
            _body: &str,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        async fn project_claim(
            &self,
            _project: &WorkProject,
            item_key: &str,
            run_id: &str,
        ) -> anyhow::Result<()> {
            if self
                .fail_project_claim_once
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                anyhow::bail!("scripted projection failure");
            }
            self.claims
                .lock()
                .await
                .push((item_key.to_string(), run_id.to_string()));
            Ok(())
        }

        async fn clear_claim(
            &self,
            _project: &WorkProject,
            item_key: &str,
            run_id: &str,
        ) -> anyhow::Result<()> {
            self.cleared
                .lock()
                .await
                .push((item_key.to_string(), run_id.to_string()));
            Ok(())
        }

        async fn gc_claim_labels(&self, _project: &WorkProject) -> anyhow::Result<u64> {
            self.gc_runs
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(0)
        }
    }

    /// Grant one item and hand back the granted claim.
    async fn granted_claim(store: &fabro_work::WorkStore, item_key: &str) -> fabro_work::WorkClaim {
        let granted = store
            .grant(&fabro_work::GrantRequest {
                project_id: "fabro".to_string(),
                item_key:   item_key.to_string(),
                run_id:     fabro_types::RunId::new(),
                lane:       "loop".to_string(),
            })
            .await
            .expect("grant");
        let fabro_work::GrantOutcome::Granted(claim) = granted else {
            panic!("the grant wins");
        };
        claim
    }

    fn gc_runs(tracker: &ScriptedTracker) -> usize {
        tracker.gc_runs.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Write one claim row's projection marker directly (the marker's
    /// age is the input under test, not a door's output).
    async fn set_projection_marker(state: &AppState, claim_id: &str, at: Option<DateTime<Utc>>) {
        sqlx::query("UPDATE work_claims SET label_projected_at_ms = ? WHERE claim_id = ?")
            .bind(at.map(|at: DateTime<Utc>| at.timestamp_millis()))
            .bind(claim_id)
            .execute(&state.db_pool)
            .await
            .expect("set the projection marker");
    }

    /// The reconciler test project (shared by the tracker and dark-forge
    /// fixtures).
    fn reconciler_test_project() -> fabro_work::WorkProject {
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
            claim_label_prefix:       "fabro:run:".to_string(),
            claim_comment_enabled:    false,
            backpressure_open_pr_cap: 0,
        }
    }

    async fn state_with(tracker: Arc<ScriptedTracker>) -> (Arc<AppState>, fabro_work::WorkStore) {
        let state = TestAppStateBuilder::new()
            .work_tracker(tracker as Arc<dyn fabro_work::TrackerProvider>)
            .build();
        let store = fabro_work::WorkStore::new(state.db_pool.clone());
        store
            .upsert_project(&reconciler_test_project())
            .await
            .expect("project upserts");
        (state, store)
    }

    /// The DARK-FORGE fixture (denkhaus/work#2167): no scripted tracker
    /// and no forge credentials, so `work_tracker_for_project` fails
    /// deterministically — the tracker-unavailable pass the old gate
    /// answered by skipping the whole project.
    async fn state_with_dark_forge() -> (Arc<AppState>, fabro_work::WorkStore) {
        let state = TestAppStateBuilder::new().build();
        let store = fabro_work::WorkStore::new(state.db_pool.clone());
        store
            .upsert_project(&reconciler_test_project())
            .await
            .expect("project upserts");
        (state, store)
    }

    /// Build one run's projection in memory (status and labels are the
    /// inputs under test, nothing else) — the shared source for the
    /// DB-seeding helper and the direct disposition unit tests.
    fn run_projection_with(
        run_id: fabro_types::RunId,
        status: fabro_types::RunStatus,
        labels: std::collections::HashMap<String, String>,
    ) -> fabro_types::RunProjection {
        let mut projection = fabro_types::RunProjection::new(
            "bench run".to_string(),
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
                labels,
                provenance: fabro_types::test_support::test_run_provenance(),
                definition_blob: None,
                spec_blob: None,
                git: None,
                fork_source_ref: None,
                admission: fabro_types::PetriAdmission::default(),
            },
            Utc::now(),
        );
        projection.status = status;
        projection
    }

    /// Seed one run's committed projection (the reconciler's read side):
    /// the status and labels are the inputs under test, nothing else.
    async fn seed_run_row(
        state: &AppState,
        run_id: fabro_types::RunId,
        status: fabro_types::RunStatus,
        labels: std::collections::HashMap<String, String>,
    ) {
        let projection = run_projection_with(run_id, status, labels);
        let pool = state.stores.run_summaries.pool();
        let mut tx = pool.begin().await.expect("seed tx");
        fabro_store::RunSummaryStore::write_petri_run_row_on_connection(
            &mut tx,
            &run_id,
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
        .bind(run_id.to_string())
        .bind(projection_json)
        .execute(&mut *tx)
        .await
        .expect("projection row seed");
        tx.commit().await.expect("seed commit");
    }

    /// Seed one run's committed projection carrying a pull request link
    /// (the finished-lap shape the merger ladder serves): the status and
    /// the PR link are the inputs under test, nothing else.
    async fn seed_run_row_with_pr(
        state: &AppState,
        run_id: fabro_types::RunId,
        status: fabro_types::RunStatus,
        pr_state: Option<fabro_types::PullRequestState>,
    ) {
        let mut projection = fabro_types::RunProjection::new(
            "test run".to_string(),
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
        projection.status = status;
        projection.pull_request = Some(fabro_types::PullRequestLink {
            owner:            "denkhaus".to_string(),
            repo:             "fabro".to_string(),
            number:           4242,
            state:            pr_state,
            merge_commit_sha: None,
        });
        let pool = state.stores.run_summaries.pool();
        let mut tx = pool.begin().await.expect("seed tx");
        fabro_store::RunSummaryStore::write_petri_run_row_on_connection(
            &mut tx,
            &run_id,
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
        .bind(run_id.to_string())
        .bind(projection_json)
        .execute(&mut *tx)
        .await
        .expect("projection row seed");
        tx.commit().await.expect("seed commit");
    }

    /// THE VERDICT-FIRST RELEASE (denkhaus/work#2168 clause 1, the
    /// red-first totality test, ADR-0061 decision 4): a granted claim
    /// whose terminal run carries a pull request and a refused verdict
    /// RELEASES IN ONE PASS. The hold seam names refusal as a releaser
    /// for every terminal-run shape ([`fabro_work::hold_reason`]), but
    /// the release arms used to live behind the awaiting-merge routing:
    /// the terminal arm's PR branch moved the claim to `awaiting_merge`
    /// and returned, deferring the verdict consult to a SECOND pass
    /// through the awaiting-merge arm — and every pass sits behind the
    /// per-project tracker gate (the tracker-unavailable `continue`
    /// skips whole project passes). A releaser that needs the next pass
    /// never fires when the cadence breaks: the 2026-12-10 pileup held
    /// live claims ~36 h past their verdicts.
    ///
    /// Boundary (the live-verified five-run shape, RETIRED by
    /// denkhaus/work#2225): a NON-terminal parked run's refused claim
    /// used to hold — the parked run's releaser was the operator's park
    /// disposition. Since work#2155 the queue admits finished parks, so
    /// refusals land on non-terminal runs and the reconciler now
    /// releases them (see
    /// [`a_refused_verdict_releases_a_finished_parks_claim`]).
    #[tokio::test]
    async fn a_refused_verdict_releases_a_pr_carrying_terminal_run_s_claim_in_one_pass() {
        let tracker = Arc::new(ScriptedTracker::default());
        let (state, store) = state_with(Arc::clone(&tracker)).await;
        let run_id = fabro_types::RunId::new();
        let granted = store
            .grant(&fabro_work::GrantRequest {
                project_id: "fabro".to_string(),
                item_key: format!("denkhaus/work/{run_id}"),
                run_id,
                lane: "loop".to_string(),
            })
            .await
            .expect("grant");
        assert!(matches!(granted, fabro_work::GrantOutcome::Granted(_)));

        // The finished lap: terminal, its open pull request recorded on
        // the stored projection (the fold's own PR anchor).
        seed_run_row_with_pr(
            &state,
            run_id,
            fabro_types::RunStatus::Succeeded {
                reason: fabro_types::SuccessReason::Completed,
            },
            Some(fabro_types::PullRequestState::Open),
        )
        .await;

        // The adjudicator refused the run.
        state
            .stores
            .run_summaries
            .platform_records()
            .append(
                &run_id,
                &fabro_store::platform_records::PlatformRecord::RunOrchestration(
                    fabro_store::platform_records::RunOrchestrationRecord {
                        field:   fabro_types::OrchestrationField::Merge,
                        verdict: fabro_types::OrchestrationVerdict::Refused,
                        by_run:  None,
                    },
                ),
                None,
            )
            .await
            .expect("verdict seed");

        // ONE pass — the release must not wait for a second one.
        let _ = run_pass(&state).await;

        assert!(
            store
                .active_claim_for_run(&run_id)
                .await
                .expect("claim read")
                .is_none(),
            "the refused verdict released the claim in the SAME pass \
             (work#2168 clause 1: the named releaser fires)"
        );
        let released = store
            .released_claims_of_run(&run_id)
            .await
            .expect("released claims read");
        assert!(
            released.iter().any(|claim| claim.release_reason.as_deref()
                == Some("merge refused: the adjudicator rejected the run")),
            "the release carries the verdict's own reason: {released:?}"
        );
    }

    /// THE FINISHED-PARK REFUSED RELEASE (denkhaus/work#2225, the
    /// 2026-12-13 claim-deadlock): the queue admits finished parks
    /// (work#2155), so the adjudicator can refuse a run that is NOT
    /// terminal — and the release arms used to live behind the
    /// terminal gate, so a parked run's refused claim held forever
    /// while nothing re-entered the run (live burn: work#1648's claim
    /// sat `granted` 1 h 40 past a 14:35 refusal, re-serve laps
    /// burning adjudication on the same item). Every finished-park
    /// reason releases on the refusal, the item returns to the queue
    /// (the re-grant wins), and the release carries the verdict's own
    /// reason.
    #[tokio::test]
    async fn a_refused_verdict_releases_a_finished_parks_claim() {
        for blocked_reason in [
            fabro_types::BlockedReason::Parked,
            fabro_types::BlockedReason::OwnerPending,
        ] {
            let tracker = Arc::new(ScriptedTracker::default());
            let (state, store) = state_with(Arc::clone(&tracker)).await;
            let run_id = fabro_types::RunId::new();
            let item_key = format!("denkhaus/work/{run_id}");
            let granted = store
                .grant(&fabro_work::GrantRequest {
                    project_id: "fabro".to_string(),
                    item_key: item_key.clone(),
                    run_id,
                    lane: "loop".to_string(),
                })
                .await
                .expect("grant");
            assert!(matches!(granted, fabro_work::GrantOutcome::Granted(_)));

            // The worker concluded, the park pins the claim: NOT terminal.
            seed_run_row(
                &state,
                run_id,
                fabro_types::RunStatus::Blocked { blocked_reason },
                std::collections::HashMap::new(),
            )
            .await;
            append_verdict(
                &state,
                &run_id,
                fabro_types::OrchestrationField::Merge,
                fabro_types::OrchestrationVerdict::Refused,
            )
            .await;

            // ONE pass releases the claim (the item is open: no view row).
            let _ = run_pass(&state).await;

            assert!(
                store
                    .active_claim_for_run(&run_id)
                    .await
                    .expect("claim read")
                    .is_none(),
                "{blocked_reason:?}: the refused verdict released the finished park's claim"
            );
            let released = store
                .released_claims_of_run(&run_id)
                .await
                .expect("released read");
            assert!(
                released.iter().any(|claim| claim.release_reason.as_deref()
                    == Some("merge refused: the adjudicator rejected the run")),
                "{blocked_reason:?}: the release carries the verdict's own reason: {released:?}"
            );
            // The queue return: the item re-grants to a fresh lap with no
            // manual release — the deadlock's whole damage healed.
            let reclaimed = store
                .grant(&fabro_work::GrantRequest {
                    project_id: "fabro".to_string(),
                    item_key:   item_key.clone(),
                    run_id:     fabro_types::RunId::new(),
                    lane:       "loop".to_string(),
                })
                .await
                .expect("re-grant");
            assert!(
                matches!(reclaimed, fabro_work::GrantOutcome::Granted(_)),
                "{blocked_reason:?}: the released item is re-claimable"
            );
        }
    }

    /// The closed-item half of the smoke arm (denkhaus/work#2225): a
    /// refused finished park on a CLOSED item releases as today — the
    /// fold reads the closed view row and the claim leaves the ledger
    /// in the same pass (the tracker-gated closed-item arm stays the
    /// live-read authority when its interval is due; this pin proves
    /// the fold arm covers the shape between checks).
    #[tokio::test]
    async fn a_refused_finished_park_on_a_closed_item_releases_as_today() {
        let tracker = Arc::new(ScriptedTracker::default());
        let (state, store) = state_with(Arc::clone(&tracker)).await;
        let run_id = fabro_types::RunId::new();
        let granted = store
            .grant(&fabro_work::GrantRequest {
                project_id: "fabro".to_string(),
                item_key: "denkhaus/work#2225".to_string(),
                run_id,
                lane: "loop".to_string(),
            })
            .await
            .expect("grant");
        assert!(matches!(granted, fabro_work::GrantOutcome::Granted(_)));

        seed_run_row(
            &state,
            run_id,
            fabro_types::RunStatus::Blocked {
                blocked_reason: fabro_types::BlockedReason::Parked,
            },
            std::collections::HashMap::new(),
        )
        .await;
        append_verdict(
            &state,
            &run_id,
            fabro_types::OrchestrationField::Merge,
            fabro_types::OrchestrationVerdict::Refused,
        )
        .await;
        state
            .stores
            .work_item_views
            .put("fabro", &fabro_work::WorkItem {
                item_key:   "denkhaus/work#2225".to_string(),
                title:      "the deadlock item".to_string(),
                body:       String::new(),
                state:      "closed".to_string(),
                labels:     Vec::new(),
                priority:   0,
                url:        "https://github.com/denkhaus/work/issues/2225".to_string(),
                updated_at: None,
                created_at: None,
                closed_at:  Some(chrono::Utc::now()),
            })
            .await
            .expect("closed view row seed");

        let _ = run_pass(&state).await;

        assert!(
            store
                .active_claim_for_run(&run_id)
                .await
                .expect("claim read")
                .is_none(),
            "the closed item's refused finished-park claim released"
        );
    }

    /// The unchanged shapes (denkhaus/work#2225): an `enabled` verdict
    /// on a finished park keeps the claim pinned (the merger's
    /// worklist, not a release), and integration evidence — an
    /// observed-merged PR — outranks the refusal on a finished park
    /// exactly as it does on every other shape (the fold answers
    /// `closable_landed`, never a release; the claim the merge ladder
    /// still owes a verdict for holds).
    #[tokio::test]
    async fn enabled_and_integration_evidence_shapes_hold_a_finished_parks_claim() {
        for (merge, pr_state) in [
            (
                fabro_types::OrchestrationVerdict::Enabled,
                None::<fabro_types::PullRequestState>,
            ),
            (
                fabro_types::OrchestrationVerdict::Refused,
                Some(fabro_types::PullRequestState::Merged),
            ),
        ] {
            let tracker = Arc::new(ScriptedTracker::default());
            let (state, store) = state_with(Arc::clone(&tracker)).await;
            let run_id = fabro_types::RunId::new();
            let granted = store
                .grant(&fabro_work::GrantRequest {
                    project_id: "fabro".to_string(),
                    item_key: format!("denkhaus/work/{run_id}"),
                    run_id,
                    lane: "loop".to_string(),
                })
                .await
                .expect("grant");
            assert!(matches!(granted, fabro_work::GrantOutcome::Granted(_)));

            let status = fabro_types::RunStatus::Blocked {
                blocked_reason: fabro_types::BlockedReason::Parked,
            };
            match pr_state {
                Some(pr_state) => {
                    seed_run_row_with_pr(&state, run_id, status, Some(pr_state)).await;
                }
                None => {
                    seed_run_row(&state, run_id, status, std::collections::HashMap::new()).await;
                }
            }
            append_verdict(
                &state,
                &run_id,
                fabro_types::OrchestrationField::Merge,
                merge,
            )
            .await;

            let _ = run_pass(&state).await;

            assert!(
                store
                    .active_claim_for_run(&run_id)
                    .await
                    .expect("claim read")
                    .is_some(),
                "merge={merge:?}, pr={pr_state:?}: the finished park's claim stays held"
            );
        }
    }

    // ── The tracker-unavailable gate (denkhaus/work#2167) ──────────────
    //
    // The forge going dark (quota exhaustion, rate limits — the
    // 2026-12-10 shape) must defer FORGE work, never suspend the
    // RELEASE machinery: the verdict maps, the stored projection and
    // the claim row are the whole evidence the verdict-driven arms
    // read, and none of it needs the tracker. These pins run the pass
    // over the dark-forge fixture (the tracker resolution fails) and
    // demand the store-side arms fire anyway.

    /// A refused verdict releases its claim with the forge DARK. On the
    /// gated tree the tracker-unavailable `continue` skipped the whole
    /// project pass and the claim held — the exact shape of the five
    /// live-verified production claims that sat ~36 h past their
    /// refused verdicts through the quota window.
    #[tokio::test]
    async fn a_dark_forge_does_not_suspend_the_refused_verdict_release() {
        let (state, store) = state_with_dark_forge().await;
        let run_id = fabro_types::RunId::new();
        let granted = store
            .grant(&fabro_work::GrantRequest {
                project_id: "fabro".to_string(),
                item_key: format!("denkhaus/work/{run_id}"),
                run_id,
                lane: "loop".to_string(),
            })
            .await
            .expect("grant");
        assert!(matches!(granted, fabro_work::GrantOutcome::Granted(_)));

        // The finished lap: terminal, its open pull request recorded on
        // the stored projection (the live-verified five-run shape).
        seed_run_row_with_pr(
            &state,
            run_id,
            fabro_types::RunStatus::Succeeded {
                reason: fabro_types::SuccessReason::Completed,
            },
            Some(fabro_types::PullRequestState::Open),
        )
        .await;
        append_verdict(
            &state,
            &run_id,
            fabro_types::OrchestrationField::Merge,
            fabro_types::OrchestrationVerdict::Refused,
        )
        .await;

        let report = run_pass(&state).await;

        assert!(
            store
                .active_claim_for_run(&run_id)
                .await
                .expect("claim read")
                .is_none(),
            "the refused verdict released the claim while the forge was dark"
        );
        let released = store
            .released_claims_of_run(&run_id)
            .await
            .expect("released claims read");
        assert!(
            released.iter().any(|claim| claim.release_reason.as_deref()
                == Some("merge refused: the adjudicator rejected the run")),
            "the dark-forge release carries the verdict's own reason: {released:?}"
        );
        assert_eq!(
            report.outbox_applied, 0,
            "the outbox drain is tracker-dependent and did not run"
        );
        assert!(
            !store
                .due(Utc::now() + Duration::minutes(10), 10)
                .await
                .unwrap()
                .is_empty(),
            "the grant's projection job stayed due: the drain never touched the forge"
        );
        assert_eq!(
            report.tracker_gated_skips, 4,
            "the pass names its deferred forge work: outbox drain + bench sweep + \
             the claim's label heal + the label collection"
        );
    }

    /// The stuck window heals with the forge DARK: an item the tracker
    /// closed while a claim held it (the view row carries the close)
    /// releases — the fold reads the stored view row, not the forge.
    #[tokio::test]
    async fn a_dark_forge_does_not_suspend_the_stuck_window_release() {
        let (state, store) = state_with_dark_forge().await;
        let run_id = fabro_types::RunId::new();
        let granted = store
            .grant(&fabro_work::GrantRequest {
                project_id: "fabro".to_string(),
                item_key: "denkhaus/work#1463".to_string(),
                run_id,
                lane: "loop".to_string(),
            })
            .await
            .expect("grant");
        let fabro_work::GrantOutcome::Granted(claim) = granted else {
            panic!("grant wins");
        };
        store.activate(&claim.claim_id).await.expect("activate");

        // Terminal run, no pull request, no verdict: the fold's release
        // answer comes from the CLOSED view row alone.
        seed_projection(&state, run_id, "stuck window run", None).await;
        state
            .stores
            .work_item_views
            .put("fabro", &fabro_work::WorkItem {
                item_key:   "denkhaus/work#1463".to_string(),
                title:      "the stuck item".to_string(),
                body:       String::new(),
                state:      "closed".to_string(),
                labels:     Vec::new(),
                priority:   0,
                url:        "https://github.com/denkhaus/work/issues/1463".to_string(),
                updated_at: None,
                created_at: None,
                closed_at:  Some(chrono::Utc::now()),
            })
            .await
            .expect("view row seed");

        let report = run_pass(&state).await;

        assert_eq!(
            report.orphans_released, 1,
            "the stuck window released while the forge was dark"
        );
        let released = store.claim(&claim.claim_id).await.unwrap().unwrap();
        assert_eq!(released.state, fabro_work::ClaimState::Released);
        assert_eq!(
            released.release_reason.as_deref(),
            Some("item closed: healing the claim hold the close left behind")
        );
    }

    /// Integration evidence lands the claim with the forge DARK: a
    /// `closable_landed` fold (the PR the platform observed MERGED, read
    /// off the stored projection) lands the awaiting-merge claim — the
    /// land bookkeeping is store-side, no forge call.
    #[tokio::test]
    async fn a_dark_forge_does_not_suspend_the_integration_land() {
        let (state, store) = state_with_dark_forge().await;
        let run_id = fabro_types::RunId::new();
        let granted = store
            .grant(&fabro_work::GrantRequest {
                project_id: "fabro".to_string(),
                item_key: "denkhaus/work#2071".to_string(),
                run_id,
                lane: "loop".to_string(),
            })
            .await
            .expect("grant");
        let fabro_work::GrantOutcome::Granted(claim) = granted else {
            panic!("grant wins");
        };
        store.activate(&claim.claim_id).await.expect("activate");
        let pr_url = "https://github.com/denkhaus/fabro/pull/2071";
        store
            .await_merge(&claim.claim_id, pr_url)
            .await
            .expect("await merge");

        seed_projection(
            &state,
            run_id,
            "merged PR run",
            Some((pr_url, Some(fabro_types::PullRequestState::Merged))),
        )
        .await;

        let report = run_pass(&state).await;

        assert_eq!(
            report.merged_landed, 1,
            "the recorded merge landed the claim while the forge was dark"
        );
        let landed = store.claim(&claim.claim_id).await.unwrap().unwrap();
        assert_eq!(
            landed.state,
            fabro_work::ClaimState::Landed,
            "the land arm fired without the tracker"
        );
    }

    /// THE DISPOSITION TABLE (denkhaus/work#2168 clause 3): every
    /// acceptance state names EXACTLY ONE reconciler disposition —
    /// release, land, close-input, or none — over the same table the
    /// claim arms consume, so the mapping cannot drift from the
    /// behavior. The table is exhaustive with no wildcard: a new
    /// acceptance state breaks the compile of
    /// [`reconciler_disposition`] itself, and this test pins the nine
    /// names against their dispositions. The fold-side half of the
    /// invariant (every reachable input combination folds to a defined
    /// state, and the answers cover all nine) lives beside the fold
    /// (fabro-work `acceptance.rs`).
    #[test]
    fn every_acceptance_state_names_exactly_one_reconciler_disposition() {
        use fabro_work::AcceptanceState;

        const RELEASE: &str = "release";
        const LAND: &str = "land";
        const CLOSE_INPUT: &str = "close-input";
        const NONE: &str = "none";
        let table = [
            (AcceptanceState::NoClaimOpenItem, NONE),
            (AcceptanceState::NoClaimClosedItem, NONE),
            (AcceptanceState::WaitingForMergeVerdict, NONE),
            (AcceptanceState::MergeRefused, RELEASE),
            (AcceptanceState::WaitingForClosable, NONE),
            (AcceptanceState::VerifiedAwaitingClose, CLOSE_INPUT),
            (AcceptanceState::ClosableLanded, LAND),
            (AcceptanceState::ClosedUnlanded, RELEASE),
            (AcceptanceState::LandedClosed, NONE),
        ];
        assert_eq!(
            table.len(),
            9,
            "the disposition table covers all nine acceptance states"
        );
        let name = |disposition| match disposition {
            ReconcilerDisposition::Release(_) => RELEASE,
            ReconcilerDisposition::Land => LAND,
            ReconcilerDisposition::CloseInput => CLOSE_INPUT,
            ReconcilerDisposition::None => NONE,
        };
        for (state, expected) in table {
            assert_eq!(
                name(reconciler_disposition(state)),
                expected,
                "{state} names exactly one disposition: {expected}"
            );
        }
        // The release arms carry their reasons (the strings the ledger
        // records), shared by every consuming arm.
        assert_eq!(
            match reconciler_disposition(AcceptanceState::MergeRefused) {
                ReconcilerDisposition::Release(reason) => reason,
                _ => unreachable!("the table above pins the release"),
            },
            "merge refused: the adjudicator rejected the run"
        );
        assert_eq!(
            match reconciler_disposition(AcceptanceState::ClosedUnlanded) {
                ReconcilerDisposition::Release(reason) => reason,
                _ => unreachable!("the table above pins the release"),
            },
            "item closed: healing the claim hold the close left behind"
        );
    }

    /// THE BENCH-ROUNDTRIP SWEEP (denkhaus/work#2023): a filing of a
    /// terminal bench run CLOSES (pass or fail — any terminal status), a
    /// live bench run's filing waits for its run to end, a row whose run
    /// is verifiably NOT bench-originated is dismissed without a close
    /// (the create door's conservative record resolved), and an item the
    /// probe already closed settles without a second close.
    #[tokio::test]
    async fn bench_roundtrip_filings_close_when_their_run_ends() {
        let tracker = Arc::new(ScriptedTracker::default());
        let (state, store) = state_with(Arc::clone(&tracker)).await;

        let ended = fabro_types::RunId::new();
        let green = fabro_types::RunId::new();
        let live = fabro_types::RunId::new();
        let misrecorded = fabro_types::RunId::new();
        // A filing whose run record is CONFIRMED gone (no seeded row):
        // the orphan verdict still sweeps (denkhaus/work#2133 pin — a
        // read error must not have narrowed this arm).
        let gone = fabro_types::RunId::new();
        let bench_labels = || {
            std::collections::HashMap::from([(
                fabro_types::BENCH_ORIGIN_LABEL_KEY.to_string(),
                "b-17".to_string(),
            )])
        };
        seed_run_row(
            &state,
            ended,
            fabro_types::RunStatus::Failed {
                reason: fabro_types::FailureReason::WorkflowError,
            },
            bench_labels(),
        )
        .await;
        seed_run_row(
            &state,
            green,
            fabro_types::RunStatus::Succeeded {
                reason: fabro_types::SuccessReason::Completed,
            },
            bench_labels(),
        )
        .await;
        seed_run_row(
            &state,
            live,
            fabro_types::RunStatus::Running,
            bench_labels(),
        )
        .await;
        seed_run_row(
            &state,
            misrecorded,
            fabro_types::RunStatus::Succeeded {
                reason: fabro_types::SuccessReason::Completed,
            },
            std::collections::HashMap::new(),
        )
        .await;

        // The debris shapes: an open item of an aborted probe, the item a
        // GREEN probe closed itself (the sweep must not re-close), and
        // an open item whose run record is gone (orphan debris).
        tracker.serve("denkhaus/work#2017", "open").await;
        tracker.serve("denkhaus/work#2013", "closed").await;
        tracker.serve("denkhaus/work#2015", "open").await;
        for (item_key, run_id) in [
            ("denkhaus/work#2017", ended),
            ("denkhaus/work#2013", green),
            ("denkhaus/work#2016", live),
            ("denkhaus/work#2012", misrecorded),
            ("denkhaus/work#2015", gone),
        ] {
            store
                .record_run_filed_item("fabro", item_key, &run_id)
                .await
                .expect("registry record");
        }

        let report = run_pass(&state).await;

        assert_eq!(
            tracker.closed.lock().await.as_slice(),
            &[
                "denkhaus/work#2017".to_string(),
                "denkhaus/work#2015".to_string()
            ],
            "the aborted probe's open debris and the confirmed-orphan \
             filing closed"
        );
        assert_eq!(report.bench_items_closed, 2);
        let unswept = store
            .unswept_run_filed_items("fabro")
            .await
            .expect("unswept read");
        assert_eq!(
            unswept
                .iter()
                .map(|row| row.item_key.as_str())
                .collect::<Vec<_>>(),
            vec!["denkhaus/work#2016"],
            "the live bench run's filing waits; every ended run's row \
             settled — closed, already-closed, or dismissed"
        );

        // The sweep is idempotent: a second pass closes nothing again.
        let report = run_pass(&state).await;
        assert_eq!(report.bench_items_closed, 0);
    }

    /// THE READ-ERROR HOLD (denkhaus/work#2133): the sweep's projection
    /// read must distinguish a read FAILURE from a missing run record —
    /// only a confirmed absence (Ok(None)) is the orphan verdict, an
    /// injected `Err` holds the row for the next pass so a transient
    /// store failure can never drive the sweep's irreversible close.
    #[test]
    fn bench_filed_disposition_separates_read_errors_from_missing_records() {
        let bench_labels = || {
            std::collections::HashMap::from([(
                fabro_types::BENCH_ORIGIN_LABEL_KEY.to_string(),
                "b-17".to_string(),
            )])
        };
        let terminal = fabro_types::RunStatus::Failed {
            reason: fabro_types::FailureReason::WorkflowError,
        };
        let live = fabro_types::RunStatus::Running;
        let projection = |status, labels| {
            Arc::new(run_projection_with(
                fabro_types::RunId::new(),
                status,
                labels,
            ))
        };

        assert_eq!(
            bench_filed_disposition(Err(anyhow::anyhow!("transient projection read failure"))),
            BenchFiledDisposition::Hold,
            "a read error holds the row — never the irreversible close"
        );
        assert_eq!(
            bench_filed_disposition(Ok(None)),
            BenchFiledDisposition::Sweep,
            "a confirmed-missing record stays the orphan verdict"
        );
        assert_eq!(
            bench_filed_disposition(Ok(Some(projection(terminal, bench_labels())))),
            BenchFiledDisposition::Sweep,
            "a terminal bench run sweeps"
        );
        assert_eq!(
            bench_filed_disposition(Ok(Some(projection(live, bench_labels())))),
            BenchFiledDisposition::Hold,
            "a live bench run waits"
        );
        assert_eq!(
            bench_filed_disposition(Ok(Some(projection(live, std::collections::HashMap::new())))),
            BenchFiledDisposition::Sweep,
            "a verifiably non-bench run is dismissed"
        );
    }

    /// The boot-burst remedy (denkhaus/work#1607): the first pass waits
    /// out the boot delay — no forge call before it — and then runs. A
    /// one-second delay keeps the test fast while leaving margins the
    /// assertion windows can trust (checks at 100ms and at 3s).
    #[tokio::test]
    async fn the_first_pass_waits_out_the_boot_delay() {
        let tracker = Arc::new(ScriptedTracker::default());
        let (state, store) = state_with(Arc::clone(&tracker)).await;
        let _claim = granted_claim(&store, "denkhaus/work#1607").await;

        let reconciler = spawn_with_boot_delay(Arc::clone(&state), Duration::seconds(1));
        // Inside the delay: the granted claim's outbox projection has
        // NOT reached the tracker — the boot burst is still parked.
        sleep(std::time::Duration::from_millis(100)).await;
        assert!(
            tracker.claims.lock().await.is_empty(),
            "no forge call before the boot delay elapsed"
        );
        // Past the delay: the first pass drained the outbox and
        // projected the claim.
        sleep(std::time::Duration::from_secs(3)).await;
        assert_eq!(
            tracker.claims.lock().await.len(),
            1,
            "the first pass ran once the boot delay elapsed"
        );
        reconciler.abort();
    }

    /// A deleted project gets no pass (denkhaus/work#1832): the pass
    /// iterates the project registry and nothing else, so once the delete
    /// door removed the record the next pass neither counts the project
    /// nor touches the tracker on its behalf.
    #[tokio::test]
    async fn a_deleted_project_gets_no_pass() {
        let tracker = Arc::new(ScriptedTracker::default());
        let (state, store) = state_with(Arc::clone(&tracker)).await;
        assert_eq!(
            run_pass(&state).await.projects,
            1,
            "the project is registered"
        );

        store
            .delete_project("fabro")
            .await
            .expect("no live claim: the deletion succeeds")
            .expect("the project exists");
        tracker.claims.lock().await.clear();
        tracker.cleared.lock().await.clear();

        let report = run_pass(&state).await;
        assert_eq!(report.projects, 0, "the deleted project is not enumerated");
        assert!(
            tracker.claims.lock().await.is_empty() && tracker.cleared.lock().await.is_empty(),
            "no tracker write names the deleted project"
        );
    }

    /// The verdict-driven release (ADR-0039 stage E) beside the
    /// pre-verdict release (denkhaus/work#1620): a terminal run WITHOUT
    /// a pull request no longer releases its claim at run-terminal —
    /// the claim holds until the adjudicator's verdict, EXCEPT the
    /// failed family with no verdict yet: such a run never enters the
    /// adjudicator's queue, so the reconciler releases it with the
    /// named reason instead. `merge: refused` releases with its own
    /// reason (the adjudicator rejected the run).
    #[tokio::test]
    async fn a_refused_run_and_a_failed_pre_verdict_run_both_release() {
        let tracker = Arc::new(ScriptedTracker::default());
        let (state, store) = state_with(Arc::clone(&tracker)).await;
        let refused_run = fabro_types::RunId::new();
        let pending_run = fabro_types::RunId::new();
        for run_id in [refused_run, pending_run] {
            let granted = store
                .grant(&fabro_work::GrantRequest {
                    project_id: "fabro".to_string(),
                    item_key: format!("denkhaus/work/{run_id}"),
                    run_id,
                    lane: "loop".to_string(),
                })
                .await
                .expect("grant");
            assert!(
                matches!(granted, fabro_work::GrantOutcome::Granted(_)),
                "the grant wins"
            );
            // A terminal run row WITHOUT a pull request (the projection
            // the reconciler reads).
            let mut projection = fabro_types::RunProjection::new(
                "failed run".to_string(),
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
            projection.status = fabro_types::RunStatus::Failed {
                reason: fabro_types::FailureReason::WorkflowError,
            };
            let pool = state.stores.run_summaries.pool();
            let mut tx = pool.begin().await.expect("seed tx");
            fabro_store::RunSummaryStore::write_petri_run_row_on_connection(
                &mut tx,
                &run_id,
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
            .bind(run_id.to_string())
            .bind(projection_json)
            .execute(&mut *tx)
            .await
            .expect("projection row seed");
            tx.commit().await.expect("seed commit");
        }

        // The adjudicator refused ONE of the two runs.
        state
            .stores
            .run_summaries
            .platform_records()
            .append(
                &refused_run,
                &fabro_store::platform_records::PlatformRecord::RunOrchestration(
                    fabro_store::platform_records::RunOrchestrationRecord {
                        field:   fabro_types::OrchestrationField::Merge,
                        verdict: fabro_types::OrchestrationVerdict::Refused,
                        by_run:  None,
                    },
                ),
                None,
            )
            .await
            .expect("verdict seed");

        let _ = run_pass(&state).await;

        let active = store
            .active_claims("fabro")
            .await
            .expect("active claims")
            .into_iter()
            .map(|claim| claim.run_id)
            .collect::<Vec<_>>();
        assert!(
            !active.contains(&pending_run),
            "the failed pre-verdict run's claim released (denkhaus/work#1620)"
        );
        assert!(
            !active.contains(&refused_run),
            "the refused run's claim released on the verdict"
        );
        let released = store
            .released_claims_of_run(&pending_run)
            .await
            .expect("released claims read");
        assert!(
            released
                .iter()
                .any(|claim| claim.release_reason.as_deref() == Some("run failed pre-verdict")),
            "the failed pre-verdict release carries the named reason"
        );
        let released = store
            .released_claims_of_run(&refused_run)
            .await
            .expect("released claims read");
        assert!(
            released.iter().any(|claim| claim.release_reason.as_deref()
                == Some("merge refused: the adjudicator rejected the run")),
            "the refused release carries the verdict's reason"
        );
    }

    /// The soft-stop park door (denkhaus/work#2091, superseding
    /// work#1995's pin): a run that soft-stops parks
    /// `blocked(soft_stop)` — NON-terminal — and since #893 the park
    /// detail reads "next run re-enters", but no door existed: the queue
    /// is terminal-only (work#2072) and the run end is claim-blind
    /// (work#1774), so the pinned claim stalled the item until a manual
    /// `fabro work release` (the 2026-12-09 heartbeat: two parked runs,
    /// both holding claims). The reconciler owns the door: the parked
    /// run's claim RELEASES with the named reason on the next pass, and
    /// the NEXT LAP can grant the item — the park record stays for the
    /// human disposition (the treadmill concern of work#1995 is the
    /// accepted trade: the human decision is the park, not the claim).
    #[tokio::test]
    async fn a_soft_stop_park_releases_its_claim_for_the_next_lap() {
        let tracker = Arc::new(ScriptedTracker::default());
        let (state, store) = state_with(Arc::clone(&tracker)).await;
        let soft_stop_run = fabro_types::RunId::new();
        let granted = store
            .grant(&fabro_work::GrantRequest {
                project_id: "fabro".to_string(),
                item_key:   format!("denkhaus/work/{soft_stop_run}"),
                run_id:     soft_stop_run,
                lane:       "loop".to_string(),
            })
            .await
            .expect("grant");
        assert!(matches!(granted, fabro_work::GrantOutcome::Granted(_)));

        // The parked run row WITHOUT a pull request: the projection the
        // reconciler reads, carrying the soft-stop park and its recorded
        // cause (the conclusion failure names the soft-stop class).
        let mut projection = fabro_types::RunProjection::new(
            "soft-stopped run".to_string(),
            fabro_types::RunSpec {
                run_id:              soft_stop_run,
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
        projection.status = fabro_types::RunStatus::Blocked {
            blocked_reason: fabro_types::BlockedReason::SoftStop,
        };
        projection.conclusion = Some(fabro_types::Conclusion::outcome_only(
            chrono::Utc::now(),
            fabro_types::outcome::StageOutcome::Succeeded,
            Some(fabro_types::RunFailure {
                reason: fabro_types::FailureReason::SoftStop,
                detail: fabro_types::FailureDetail::new(
                    "soft stop — parked for a decision: retry, archive, or fix-forward",
                    fabro_types::FailureCategory::TransientInfra,
                ),
            }),
        ));
        let pool = state.stores.run_summaries.pool();
        let mut tx = pool.begin().await.expect("seed tx");
        fabro_store::RunSummaryStore::write_petri_run_row_on_connection(
            &mut tx,
            &soft_stop_run,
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
        .bind(soft_stop_run.to_string())
        .bind(projection_json)
        .execute(&mut *tx)
        .await
        .expect("projection row seed");
        tx.commit().await.expect("seed commit");

        // One pass releases the parked run's claim; the second proves
        // the release is terminal (no re-grant loop of its own).
        let _ = run_pass(&state).await;
        let _ = run_pass(&state).await;

        assert!(
            store
                .active_claim_for_run(&soft_stop_run)
                .await
                .expect("claim read")
                .is_none(),
            "the soft-stop park no longer holds a live claim (work#2091: the claim is never the casualty)"
        );
        let released = store
            .released_claims_of_run(&soft_stop_run)
            .await
            .expect("released claims read");
        assert!(
            released.iter().any(|claim| claim.release_reason.as_deref()
                == Some("run parked soft_stop: freeing the item for the next lap")),
            "the soft-stop release carries the named reason"
        );

        // The closes-when pin (work#2091): the parked lap's item is
        // grantable by the NEXT LAP without manual release.
        let next_lap_run = fabro_types::RunId::new();
        let regrant = store
            .grant(&fabro_work::GrantRequest {
                project_id: "fabro".to_string(),
                item_key:   format!("denkhaus/work/{soft_stop_run}"),
                run_id:     next_lap_run,
                lane:       "loop".to_string(),
            })
            .await
            .expect("regrant");
        assert!(
            matches!(regrant, fabro_work::GrantOutcome::Granted(_)),
            "the next lap grants the parked item's key without manual release"
        );
    }

    /// The run-exit claim release over a RESUMED terminal completion
    /// (denkhaus/work#2055's second gap): a run that succeeded, parked
    /// on its publish channel, and resumed to succeeded still reaches
    /// the reconciler's terminal arm. The resumed PR run's claim moves
    /// to `awaiting_merge` (the 01M98DE5S6/#1698 shape — a granted
    /// claim that outlived the resumed exit), and the resumed PR-less
    /// run with a refused verdict releases (the KQNKZ shape). The
    /// ladder is the REAL record stream through `run_records` — the
    /// fold's park/resume channel is the shape under test, not a
    /// hand-seeded terminal row.
    #[tokio::test]
    async fn a_resumed_terminal_completion_still_settles_its_claim() {
        use fabro_store::platform_records::{
            PlatformRecord, PullRequestLinkedRecord, RunCreatedRecord, RunLifecycleKind,
        };

        use crate::server::run_records;

        let tracker = Arc::new(ScriptedTracker::default());
        let (state, store) = state_with(Arc::clone(&tracker)).await;
        let with_pr = fabro_types::RunId::new();
        let without_pr = fabro_types::RunId::new();

        for run_id in [with_pr, without_pr] {
            let granted = store
                .grant(&fabro_work::GrantRequest {
                    project_id: "fabro".to_string(),
                    item_key: format!("denkhaus/work/{run_id}"),
                    run_id,
                    lane: "loop".to_string(),
                })
                .await
                .expect("grant");
            assert!(matches!(granted, fabro_work::GrantOutcome::Granted(_)));

            run_records::append(
                &state,
                run_id,
                PlatformRecord::RunCreated(RunCreatedRecord {
                    spec:         fabro_types::test_support::test_run_spec(),
                    title:        None,
                    parent_id:    None,
                    retried_from: None,
                    web_url:      None,
                }),
            )
            .await
            .expect("the created record appends");
            // The queue ladder, the terminal success, the publish-park
            // flip, and the resume — the real sweep sequence.
            let completed = fabro_types::RunStatus::Succeeded {
                reason: fabro_types::SuccessReason::Completed,
            };
            let parked = fabro_types::RunStatus::Blocked {
                blocked_reason: fabro_types::BlockedReason::Parked,
            };
            for (kind, status) in [
                (RunLifecycleKind::Runnable, fabro_types::RunStatus::Runnable),
                (RunLifecycleKind::Starting, fabro_types::RunStatus::Starting),
                (RunLifecycleKind::Running, fabro_types::RunStatus::Running),
                (RunLifecycleKind::Succeeded, completed),
                (RunLifecycleKind::Blocked, parked),
                (RunLifecycleKind::Succeeded, completed),
            ] {
                run_records::lifecycle(&state, run_id, run_records::transition(kind, status))
                    .await
                    .expect("the ladder step appends");
            }
        }

        // The PR run's open pull request: the terminal arm moves its
        // claim to awaiting_merge with the URL.
        run_records::append(
            &state,
            with_pr,
            PlatformRecord::PullRequestLinked(PullRequestLinkedRecord {
                owner:  "denkhaus".to_string(),
                repo:   "fabro".to_string(),
                number: 7,
            }),
        )
        .await
        .expect("the pull request link appends");
        // The PR-less run's refused verdict: the terminal arm releases.
        state
            .stores
            .run_summaries
            .platform_records()
            .append(
                &without_pr,
                &PlatformRecord::RunOrchestration(
                    fabro_store::platform_records::RunOrchestrationRecord {
                        field:   fabro_types::OrchestrationField::Merge,
                        verdict: fabro_types::OrchestrationVerdict::Refused,
                        by_run:  None,
                    },
                ),
                None,
            )
            .await
            .expect("verdict seed");

        // Fixture self-checks: the fold resumed BOTH runs to terminal
        // succeeded (a silent fold failure fails loudly here, never
        // passes the claim assertions vacuously).
        for run_id in [with_pr, without_pr] {
            let projection = run_records::projection(&state, run_id)
                .await
                .expect("the projection reads")
                .expect("the projection exists");
            assert_eq!(
                projection.status,
                fabro_types::RunStatus::Succeeded {
                    reason: fabro_types::SuccessReason::Completed,
                },
                "the resumed run reads terminal succeeded"
            );
        }
        let pr_projection = run_records::projection(&state, with_pr)
            .await
            .expect("the projection reads")
            .expect("the projection exists");
        assert!(
            pr_projection.pull_request.is_some(),
            "fixture check: the PR run's projection carries its pull request link"
        );

        // Two passes: the settle is idempotent — the first pass moves
        // or releases, the second finds nothing to repeat.
        let _ = run_pass(&state).await;
        let _ = run_pass(&state).await;

        let claim = store
            .active_claim_for_run(&with_pr)
            .await
            .expect("claim read")
            .expect("the PR run's claim lives at awaiting_merge");
        assert_eq!(
            claim.state,
            fabro_work::ClaimState::AwaitingMerge,
            "the resumed PR run's claim moved off granted"
        );
        assert!(
            claim.pr_url.is_some(),
            "the awaiting-merge claim carries the pull request URL"
        );
        assert!(
            store
                .active_claim_for_run(&without_pr)
                .await
                .expect("claim read")
                .is_none(),
            "the resumed refused run no longer holds a live claim"
        );
        let released = store
            .released_claims_of_run(&without_pr)
            .await
            .expect("released claims read");
        assert!(
            released.iter().any(|claim| claim.release_reason.as_deref()
                == Some("merge refused: the adjudicator rejected the run")),
            "the resumed completion released through the verdict's own reason: {released:?}"
        );
    }

    /// Owner park pinning (work#1345): a failed run dragged to blocked is
    /// `Blocked { owner_pending }` — NON-terminal — so the reconciler
    /// holds its claim indefinitely: no other run can pick the item while
    /// the owner signals retry intent. The park, not the verdict, decides.
    #[tokio::test]
    async fn an_owner_parked_run_pins_its_claim_across_passes() {
        let tracker = Arc::new(ScriptedTracker::default());
        let (state, store) = state_with(Arc::clone(&tracker)).await;
        let parked_run = fabro_types::RunId::new();
        let granted = store
            .grant(&fabro_work::GrantRequest {
                project_id: "fabro".to_string(),
                item_key:   format!("denkhaus/work/{parked_run}"),
                run_id:     parked_run,
                lane:       "loop".to_string(),
            })
            .await
            .expect("grant");
        assert!(matches!(granted, fabro_work::GrantOutcome::Granted(_)));

        let mut projection = fabro_types::RunProjection::new(
            "owner-parked run".to_string(),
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
        projection.status = fabro_types::RunStatus::Blocked {
            blocked_reason: fabro_types::BlockedReason::OwnerPending,
        };
        projection.conclusion = Some(fabro_types::Conclusion {
            timestamp:            chrono::Utc::now(),
            status:               fabro_types::outcome::StageOutcome::Failed {
                retry_requested: false,
            },
            timing:               fabro_types::RunTiming::default(),
            failure:              Some(fabro_types::RunFailure {
                reason: fabro_types::FailureReason::WorkflowError,
                detail: fabro_types::outcome::FailureDetail::new(
                    "workflow error",
                    fabro_types::outcome::FailureCategory::Deterministic,
                ),
            }),
            final_git_commit_sha: None,
            stages:               Vec::new(),
            usage:                None,
            diff:                 fabro_types::RunDiff::default(),
            total_retries:        0,
        });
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

        // Two passes: the pin holds — the reconciler neither releases the
        // claim nor moves it to awaiting_merge while the park stands.
        let _ = run_pass(&state).await;
        let _ = run_pass(&state).await;

        let active = store.active_claims("fabro").await.expect("active claims");
        assert!(
            active.iter().any(|claim| claim.run_id == parked_run),
            "the owner-parked run's claim stays pinned across reconciler passes"
        );
        let claim = store
            .active_claim_for_run(&parked_run)
            .await
            .expect("claim read")
            .expect("claim still live");
        assert_ne!(
            claim.state,
            fabro_work::ClaimState::Released,
            "the parked run's claim never releases while parked"
        );
    }

    /// The fold-driven refused arm over an `awaiting_merge` claim
    /// (denkhaus/work#1555): the pass releases exactly the fold's
    /// `merge_refused` state — read through the acceptance fold, not a
    /// raw verdict comparison.
    #[tokio::test]
    async fn the_pass_releases_an_awaiting_merge_claim_the_fold_reads_refused() {
        let tracker = Arc::new(ScriptedTracker::default());
        let (state, store) = state_with(Arc::clone(&tracker)).await;
        let run_id = fabro_types::RunId::new();
        let granted = store
            .grant(&fabro_work::GrantRequest {
                project_id: "fabro".to_string(),
                item_key: "denkhaus/work#1555".to_string(),
                run_id,
                lane: "loop".to_string(),
            })
            .await
            .expect("grant");
        let fabro_work::GrantOutcome::Granted(claim) = granted else {
            panic!("grant wins");
        };
        store.activate(&claim.claim_id).await.expect("activate");
        let pr_url = "https://github.com/denkhaus/fabro/pull/1555";
        store
            .await_merge(&claim.claim_id, pr_url)
            .await
            .expect("await merge");

        // A terminal run row WITH the open pull request.
        seed_projection(&state, run_id, "refused PR run", Some((pr_url, None))).await;
        // The adjudicator refused the run.
        append_verdict(
            &state,
            &run_id,
            fabro_types::OrchestrationField::Merge,
            fabro_types::OrchestrationVerdict::Refused,
        )
        .await;

        let report = run_pass(&state).await;
        assert_eq!(
            report.orphans_released, 1,
            "the fold's refused arm released"
        );
        let released = store.claim(&claim.claim_id).await.unwrap().unwrap();
        assert_eq!(released.state, fabro_work::ClaimState::Released);
        assert_eq!(
            released.release_reason.as_deref(),
            Some("merge refused: the adjudicator rejected the run")
        );
    }

    /// Integration evidence outranks a stale refusal INSIDE the fold
    /// (denkhaus/work#1555): a PR the platform observed MERGED lands the
    /// claim (denkhaus/work#2071) even when the adjudicator's verdict
    /// said refused — the work is in the target; releasing would strand
    /// the land bookkeeping, so the land arm fires, never the refused
    /// release.
    #[tokio::test]
    async fn an_externally_merged_pr_survives_a_stale_refusal() {
        let tracker = Arc::new(ScriptedTracker::default());
        let (state, store) = state_with(Arc::clone(&tracker)).await;
        let run_id = fabro_types::RunId::new();
        let granted = store
            .grant(&fabro_work::GrantRequest {
                project_id: "fabro".to_string(),
                item_key: "denkhaus/work#1556".to_string(),
                run_id,
                lane: "loop".to_string(),
            })
            .await
            .expect("grant");
        let fabro_work::GrantOutcome::Granted(claim) = granted else {
            panic!("grant wins");
        };
        store.activate(&claim.claim_id).await.expect("activate");
        let pr_url = "https://github.com/denkhaus/fabro/pull/1556";
        store
            .await_merge(&claim.claim_id, pr_url)
            .await
            .expect("await merge");

        seed_projection(
            &state,
            run_id,
            "externally merged PR run",
            Some((pr_url, Some(fabro_types::PullRequestState::Merged))),
        )
        .await;
        append_verdict(
            &state,
            &run_id,
            fabro_types::OrchestrationField::Merge,
            fabro_types::OrchestrationVerdict::Refused,
        )
        .await;

        let report = run_pass(&state).await;
        assert_eq!(
            report.merged_landed, 1,
            "the observed merge landed the claim through the land arm"
        );
        let landed = store.claim(&claim.claim_id).await.unwrap().unwrap();
        assert_eq!(
            landed.state,
            fabro_work::ClaimState::Landed,
            "the observed merge outranks the stale refusal: the claim LANDS, never releases"
        );
        assert!(
            landed.release_reason.is_none(),
            "a land never writes a release reason"
        );
    }

    /// The regression pin of denkhaus/work#2071: an `awaiting_merge`
    /// claim whose run's PR is recorded MERGED (and the run terminal)
    /// transitions automatically — the pass lands it, and the lane
    /// GRANTS again while such a claim exists. The production shape: a
    /// succeeded run, its PR merged, no verdicts at all (the closing
    /// pass never ran), and three `fabro_work_next` attempts all
    /// blocked by the pinned lane.
    #[tokio::test]
    async fn a_recorded_merged_pr_lands_its_awaiting_merge_claim_and_grants_again() {
        let tracker = Arc::new(ScriptedTracker::default());
        let (state, store) = state_with(Arc::clone(&tracker)).await;
        let run_id = fabro_types::RunId::new();
        let granted = store
            .grant(&fabro_work::GrantRequest {
                project_id: "fabro".to_string(),
                item_key: "denkhaus/work#2071".to_string(),
                run_id,
                lane: "loop".to_string(),
            })
            .await
            .expect("grant");
        let fabro_work::GrantOutcome::Granted(claim) = granted else {
            panic!("grant wins");
        };
        store.activate(&claim.claim_id).await.expect("activate");
        let pr_url = "https://github.com/denkhaus/fabro/pull/2071";
        store
            .await_merge(&claim.claim_id, pr_url)
            .await
            .expect("await merge");

        // The terminal run row with its PR recorded MERGED; no verdicts
        // at all — the closing pass never ran.
        seed_projection(
            &state,
            run_id,
            "merged PR run",
            Some((pr_url, Some(fabro_types::PullRequestState::Merged))),
        )
        .await;

        // Before the fix this pass left the claim at awaiting_merge and
        // the lane unclaimable; now it lands.
        let report = run_pass(&state).await;
        assert_eq!(report.merged_landed, 1, "the merged PR landed the claim");
        let landed = store.claim(&claim.claim_id).await.unwrap().unwrap();
        assert_eq!(landed.state, fabro_work::ClaimState::Landed);
        assert!(landed.pr_url.as_deref() == Some(pr_url));

        // The lane grants again: a new run's claim on the same item
        // wins while the landed claim exists.
        let successor = fabro_types::RunId::new();
        let regranted = store
            .grant(&fabro_work::GrantRequest {
                project_id: "fabro".to_string(),
                item_key:   "denkhaus/work#2071".to_string(),
                run_id:     successor,
                lane:       "develop".to_string(),
            })
            .await
            .expect("grant read");
        assert!(
            matches!(regranted, fabro_work::GrantOutcome::Granted(_)),
            "the develop lane grants again while the merged claim is landed"
        );
    }

    /// THE LANE-BACKPRESSURE ESCALATION (denkhaus/work#2141): an
    /// `awaiting_merge` claim held past the escalation bound names the
    /// stall on the blocking run's stream — one `run.notice` record
    /// with the `awaiting_merge_stalled` code, warn level, naming the
    /// claim, item, run and pull request — and the second pass does
    /// not repeat the episode's notice. A claim inside the bound stays
    /// silent.
    #[tokio::test]
    async fn an_overdue_awaiting_merge_claim_escalates_once() {
        let tracker = Arc::new(ScriptedTracker::default());
        let (state, store) = state_with(Arc::clone(&tracker)).await;
        let run_id = fabro_types::RunId::new();
        let granted = store
            .grant(&fabro_work::GrantRequest {
                project_id: "fabro".to_string(),
                item_key: "denkhaus/work#2141".to_string(),
                run_id,
                lane: "loop".to_string(),
            })
            .await
            .expect("grant");
        let fabro_work::GrantOutcome::Granted(claim) = granted else {
            panic!("grant wins");
        };
        store.activate(&claim.claim_id).await.expect("activate");
        let pr_url = "https://github.com/denkhaus/fabro/pull/936";
        store
            .await_merge(&claim.claim_id, pr_url)
            .await
            .expect("await merge");
        // The production shape: the run ended, its pull request open,
        // nothing merged or refused — the claim simply holds and the
        // lane stays blocked.
        seed_projection(
            &state,
            run_id,
            "stalled merge run",
            Some((pr_url, Some(fabro_types::PullRequestState::Open))),
        )
        .await;

        // Inside the bound: the claim is silent.
        let report = run_pass(&state).await;
        assert_eq!(
            report.merge_stalls_escalated, 0,
            "a fresh claim stays silent"
        );
        assert!(
            stall_notices(&state, run_id).await.is_empty(),
            "no notice inside the bound"
        );

        // The synthetic overdue claim: the awaiting-merge transition is
        // backdated past the escalation bound.
        let overdue =
            Utc::now() - fabro_work::AWAITING_MERGE_ESCALATION_AFTER - Duration::minutes(1);
        sqlx::query(
            "UPDATE work_claim_events SET at_ms = ? \
             WHERE claim_id = ? AND to_state = 'awaiting_merge'",
        )
        .bind(overdue.timestamp_millis())
        .bind(&claim.claim_id)
        .execute(&state.db_pool)
        .await
        .expect("backdate the awaiting-merge transition");

        let report = run_pass(&state).await;
        assert_eq!(
            report.merge_stalls_escalated, 1,
            "the overdue claim escalates"
        );
        let notices = stall_notices(&state, run_id).await;
        assert_eq!(notices.len(), 1, "one notice per episode: {notices:?}");
        let notice = match &notices[0].record {
            PlatformRecord::RunNotice(notice) => notice,
            other => panic!("expected a run notice, got {other:?}"),
        };
        assert_eq!(notice.level, fabro_types::RunNoticeLevel::Warn);
        assert_eq!(
            notice.code,
            fabro_types::RunNoticeCode::AwaitingMergeStalled.to_string()
        );
        assert!(
            notice.message.contains(&claim.claim_id),
            "{}",
            notice.message
        );
        assert!(
            notice.message.contains("denkhaus/work#2141"),
            "{}",
            notice.message
        );
        assert!(notice.message.contains(pr_url), "{}", notice.message);

        // The second pass names the episode once — no repeat.
        let report = run_pass(&state).await;
        assert_eq!(
            report.merge_stalls_escalated, 0,
            "the episode is already named"
        );
        assert_eq!(
            stall_notices(&state, run_id).await.len(),
            1,
            "still exactly one notice"
        );

        // The idempotency answer lives on the claim row (denkhaus/work#2145):
        // the marker is set after the notice is appended, and the sweep
        // reads it there — not by scanning the run's filed records.
        let escalated = store
            .claim(&claim.claim_id)
            .await
            .expect("claim read")
            .expect("claim present");
        assert!(
            escalated.merge_stall_escalated_at.is_some(),
            "the escalation marker sits on the claim row"
        );
    }

    /// The escalation notices of one run — the `awaiting_merge_stalled`
    /// code only, the arm's own read side.
    async fn stall_notices(
        state: &AppState,
        run_id: fabro_types::RunId,
    ) -> Vec<StoredPlatformRecord> {
        state
            .stores
            .run_summaries
            .platform_records()
            .read_kind(&run_id, PlatformRecordKind::RunNotice)
            .await
            .expect("notice read")
            .into_iter()
            .filter(|stored| {
                matches!(
                    &stored.record,
                    PlatformRecord::RunNotice(notice)
                        if notice.code
                            == fabro_types::RunNoticeCode::AwaitingMergeStalled.to_string()
                )
            })
            .collect()
    }

    /// The stuck window heals (denkhaus/work#1555): an item the tracker
    /// closed while a claim still holds it — the close verb's two-phase
    /// failure window, the #1463 class — releases with the healing
    /// reason instead of pinning the item forever.
    #[tokio::test]
    async fn a_closed_item_with_a_live_claim_releases_as_the_stuck_window() {
        let tracker = Arc::new(ScriptedTracker::default());
        let (state, store) = state_with(Arc::clone(&tracker)).await;
        let run_id = fabro_types::RunId::new();
        let granted = store
            .grant(&fabro_work::GrantRequest {
                project_id: "fabro".to_string(),
                item_key: "denkhaus/work#1463".to_string(),
                run_id,
                lane: "loop".to_string(),
            })
            .await
            .expect("grant");
        let fabro_work::GrantOutcome::Granted(claim) = granted else {
            panic!("grant wins");
        };
        store.activate(&claim.claim_id).await.expect("activate");

        // Terminal run, no pull request, no verdict: without the closed
        // item the fold would hold (adjudication pending).
        seed_projection(&state, run_id, "stuck window run", None).await;
        // The view store's row says the item CLOSED — the tracker-side
        // truth the close verb committed before its claim half failed.
        state
            .stores
            .work_item_views
            .put("fabro", &fabro_work::WorkItem {
                item_key:   "denkhaus/work#1463".to_string(),
                title:      "the stuck item".to_string(),
                body:       String::new(),
                state:      "closed".to_string(),
                labels:     Vec::new(),
                priority:   0,
                url:        "https://github.com/denkhaus/work/issues/1463".to_string(),
                updated_at: None,
                created_at: None,
                closed_at:  Some(chrono::Utc::now()),
            })
            .await
            .expect("view row seed");

        let report = run_pass(&state).await;
        assert_eq!(report.orphans_released, 1, "the stuck window released");
        let released = store.claim(&claim.claim_id).await.unwrap().unwrap();
        assert_eq!(released.state, fabro_work::ClaimState::Released);
        assert_eq!(
            released.release_reason.as_deref(),
            Some("item closed: healing the claim hold the close left behind")
        );
    }

    /// Backdate a claim's grant time: the age is the input under test
    /// (the closed-item check's due rule), not a door's output.
    async fn backdate_grant(state: &AppState, claim_id: &str, age: Duration) {
        sqlx::query("UPDATE work_claims SET granted_at_ms = ? WHERE claim_id = ?")
            .bind((Utc::now() - age).timestamp_millis())
            .bind(claim_id)
            .execute(&state.db_pool)
            .await
            .expect("backdate the grant");
    }

    /// THE CLOSED-ITEM RELEASE (denkhaus/work#2153): a granted claim on
    /// an item the tracker closed — the pool's stale-view grant, held by
    /// a LIVE run, the incident's parked lap — releases on the
    /// reconciler pass, without an operator, before any run-state arm
    /// gets to hold it. The check is interval-bound: a claim younger than
    /// the interval costs no tracker call, and a released claim is never
    /// read again.
    #[tokio::test]
    async fn a_granted_claim_on_an_item_the_tracker_closed_releases() {
        let item = "denkhaus/work#2153";
        let tracker = Arc::new(ScriptedTracker::default());
        let (state, store) = state_with(Arc::clone(&tracker)).await;
        tracker.serve(item, "closed").await;
        let claim = granted_claim(&store, item).await;
        store.activate(&claim.claim_id).await.expect("activate");

        // The run is LIVE: nothing else in the pass would release.
        seed_run_row(
            &state,
            claim.run_id,
            fabro_types::RunStatus::Running,
            std::collections::HashMap::new(),
        )
        .await;

        // A fresh claim is not due: the pool read the item live at the
        // grant.
        let fresh = run_pass(&state).await;
        assert_eq!(
            fresh.closed_claims_released, 0,
            "a fresh claim is not re-read"
        );
        assert!(
            tracker.gets.lock().await.is_empty(),
            "no tracker read for a fresh claim"
        );

        backdate_grant(
            &state,
            &claim.claim_id,
            CLOSED_ITEM_CHECK_INTERVAL + Duration::minutes(1),
        )
        .await;
        let report = run_pass(&state).await;
        assert_eq!(
            report.closed_claims_released, 1,
            "the closed item released the claim"
        );
        assert_eq!(report.orphans_released, 1, "the release counts as one");
        assert_eq!(
            *tracker.gets.lock().await,
            vec![item.to_string()],
            "one live read"
        );
        let released = store.claim(&claim.claim_id).await.unwrap().unwrap();
        assert_eq!(released.state, fabro_work::ClaimState::Released);
        assert!(
            released.release_reason.as_deref().is_some_and(
                |reason| reason.contains("item closed") && reason.contains("work#2153")
            ),
            "the release reason names the closed item: {:?}",
            released.release_reason
        );

        let after = run_pass(&state).await;
        assert_eq!(
            after.closed_claims_released, 0,
            "a released claim is settled"
        );
        assert_eq!(
            *tracker.gets.lock().await,
            vec![item.to_string()],
            "no second read"
        );
    }

    /// The open control (denkhaus/work#2153): a due claim whose item the
    /// tracker answers OPEN holds — the release is the closed answer's
    /// alone — and an item the tracker no longer has is not a close.
    #[tokio::test]
    async fn a_due_claim_on_an_open_item_holds() {
        let item = "denkhaus/work#2153-open";
        let tracker = Arc::new(ScriptedTracker::default());
        let (state, store) = state_with(Arc::clone(&tracker)).await;
        tracker.serve(item, "open").await;
        let claim = granted_claim(&store, item).await;
        let gone = granted_claim(&store, "denkhaus/work#2153-gone").await;
        seed_run_row(
            &state,
            claim.run_id,
            fabro_types::RunStatus::Running,
            std::collections::HashMap::new(),
        )
        .await;
        seed_run_row(
            &state,
            gone.run_id,
            fabro_types::RunStatus::Running,
            std::collections::HashMap::new(),
        )
        .await;
        for id in [&claim.claim_id, &gone.claim_id] {
            backdate_grant(
                &state,
                id,
                CLOSED_ITEM_CHECK_INTERVAL + Duration::minutes(1),
            )
            .await;
        }

        let report = run_pass(&state).await;
        assert_eq!(
            report.closed_claims_released, 0,
            "no closed item, no release"
        );
        assert_eq!(report.orphans_released, 0, "both claims hold");
        for id in [&claim.claim_id, &gone.claim_id] {
            assert_eq!(
                store.claim(id).await.unwrap().unwrap().state,
                fabro_work::ClaimState::Granted
            );
        }
        // Interval-bound: the next pass re-reads neither.
        let again = run_pass(&state).await;
        assert_eq!(again.closed_claims_released, 0);
        assert_eq!(
            tracker.gets.lock().await.len(),
            2,
            "one live read per due claim, per interval"
        );
    }

    /// denkhaus/work#1857: the outbox owns the claim-label projection. A
    /// claim whose marker is fresh costs ZERO forge calls on every later
    /// pass — the sweep no longer re-projects each live claim every
    /// 30 seconds.
    #[tokio::test]
    async fn a_freshly_projected_claim_costs_no_forge_call_on_later_passes() {
        let tracker = Arc::new(ScriptedTracker::default());
        let (state, store) = state_with(Arc::clone(&tracker)).await;
        let claim = granted_claim(&store, "denkhaus/work#1857a").await;

        let first = run_pass(&state).await;
        assert_eq!(
            first.outbox_applied, 1,
            "the outbox drain applies the grant's projection job"
        );
        assert_eq!(
            first.labels_set, 0,
            "the sweep finds the marker the drain wrote and stays silent"
        );
        assert_eq!(
            tracker.claims.lock().await.len(),
            1,
            "projected exactly once"
        );

        for _ in 0..3 {
            let report = run_pass(&state).await;
            assert_eq!(report.labels_set, 0, "a fresh marker is never re-projected");
        }
        assert_eq!(
            tracker.claims.lock().await.len(),
            1,
            "three further passes cost no forge call"
        );
        let marked = store.claim(&claim.claim_id).await.unwrap().unwrap();
        assert!(
            marked.label_projected_at.is_some(),
            "the drain's completion wrote the marker"
        );
    }

    /// denkhaus/work#2130: the stale-mirror arm. A linked item's view
    /// row past the deletion door's freshness threshold is re-read from
    /// the forge within ONE pass, so the run's deletion verdict clears
    /// its stale flag at the first reconciler pass after a restart —
    /// not at the next (at most hourly) mirror refresh. A fresh row
    /// costs the next pass nothing.
    #[tokio::test]
    async fn a_stale_linked_item_row_refreshes_within_one_pass() {
        let item = "denkhaus/work#2130";
        let tracker = Arc::new(ScriptedTracker::default());
        tracker.served_items.lock().await.push(WorkItem {
            item_key:   item.to_string(),
            title:      "the linked item".to_string(),
            body:       String::new(),
            state:      "closed".to_string(),
            labels:     Vec::new(),
            priority:   0,
            url:        format!("https://github.com/denkhaus/work/issues/{item}"),
            updated_at: None,
            created_at: None,
            closed_at:  Some(Utc::now()),
        });
        let (state, store) = state_with(Arc::clone(&tracker)).await;
        let run_id = fabro_types::RunId::new();
        seed_projection(&state, run_id, "stale mirror run", None).await;
        let seq = state
            .stores
            .run_summaries
            .platform_records()
            .append(
                &run_id,
                &PlatformRecord::ObservationRecorded(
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
            .expect("the observation record appends")
            .seq;
        store
            .link_observation("fabro", item, &run_id, seq)
            .await
            .expect("the link seeds");
        state
            .stores
            .work_item_views
            .put("fabro", &WorkItem {
                item_key:   item.to_string(),
                title:      "the linked item".to_string(),
                body:       String::new(),
                state:      "closed".to_string(),
                labels:     Vec::new(),
                priority:   0,
                url:        format!("https://github.com/denkhaus/work/issues/{item}"),
                updated_at: None,
                created_at: None,
                closed_at:  Some(Utc::now()),
            })
            .await
            .expect("the view row seeds");
        // The row's fetch age passes the deletion door's threshold: the
        // mirror's own write is the fact the trust mark reads, so the
        // fixture moves that fact.
        let stale = Utc::now().timestamp_millis()
            - crate::server::handler::deletion::LINKED_ITEM_STATE_STALE_AFTER_MS
            - 60_000;
        sqlx::query(
            "UPDATE work_item_views SET fetched_at_ms = ? WHERE project_id = ? AND item_key = ?",
        )
        .bind(stale)
        .bind("fabro")
        .bind(item)
        .execute(&state.db_pool)
        .await
        .expect("backdate the view row");

        let facts = crate::server::handler::deletion::deletion_facts_of(&state, &run_id)
            .await
            .expect("the gatherer reads the run");
        assert!(
            facts.state_stale,
            "the backdated row marks the verdict stale before the pass"
        );

        let report = run_pass(&state).await;
        assert_eq!(
            report.mirror_refreshed, 1,
            "the stale row refreshed within one pass"
        );
        assert_eq!(
            tracker.gets.lock().await.as_slice(),
            [item.to_string()],
            "the forge read exactly the stale item"
        );

        let facts = crate::server::handler::deletion::deletion_facts_of(&state, &run_id)
            .await
            .expect("the gatherer reads the run");
        assert!(
            !facts.state_stale,
            "the refreshed row clears the stale flag within one pass"
        );

        // A fresh row costs the next pass nothing.
        let report = run_pass(&state).await;
        assert_eq!(report.mirror_refreshed, 0, "a fresh row is not re-read");
        assert_eq!(tracker.gets.lock().await.len(), 1, "no second forge read");
    }

    /// A claim WITHOUT a marker (the row was never projected, or the
    /// marker was lost) is projected exactly once by the sweep and then
    /// marked; a marker older than the grace window is re-asserted once
    /// and refreshed.
    #[tokio::test]
    async fn a_claim_without_a_marker_is_projected_once_and_then_marked() {
        let tracker = Arc::new(ScriptedTracker::default());
        let (state, store) = state_with(Arc::clone(&tracker)).await;
        let claim = granted_claim(&store, "denkhaus/work#1857b").await;
        run_pass(&state).await;
        assert_eq!(tracker.claims.lock().await.len(), 1);

        set_projection_marker(&state, &claim.claim_id, None).await;
        let report = run_pass(&state).await;
        assert_eq!(report.labels_set, 1, "the missing marker is healed once");
        assert_eq!(tracker.claims.lock().await.len(), 2);
        let marked = store.claim(&claim.claim_id).await.unwrap().unwrap();
        assert!(
            marked.label_projected_at.is_some(),
            "the sweep's projection wrote the marker"
        );

        run_pass(&state).await;
        assert_eq!(
            tracker.claims.lock().await.len(),
            2,
            "the healed marker stops the next pass"
        );

        // Age the marker beyond the grace window: the sweep re-asserts
        // the label once and refreshes the marker.
        let stale = Utc::now() - LABEL_GRACE - Duration::minutes(1);
        set_projection_marker(&state, &claim.claim_id, Some(stale)).await;
        let report = run_pass(&state).await;
        assert_eq!(report.labels_set, 1, "a stale marker is re-asserted");
        assert_eq!(tracker.claims.lock().await.len(), 3);
        let refreshed = store.claim(&claim.claim_id).await.unwrap().unwrap();
        assert!(
            refreshed.label_projected_at.is_some_and(|at| at > stale),
            "the re-assertion refreshed the marker"
        );
    }

    /// An awaiting-merge claim's label is cleared ONCE: the clear marker
    /// (written by the outbox completion) keeps every later pass off the
    /// forge.
    #[tokio::test]
    async fn an_awaiting_merge_claim_is_cleared_once_not_per_pass() {
        let tracker = Arc::new(ScriptedTracker::default());
        let (state, store) = state_with(Arc::clone(&tracker)).await;
        let claim = granted_claim(&store, "denkhaus/work#1857c").await;
        store.activate(&claim.claim_id).await.expect("activate");
        store
            .await_merge(
                &claim.claim_id,
                "https://github.com/denkhaus/fabro/pull/1857",
            )
            .await
            .expect("await merge");

        let first = run_pass(&state).await;
        assert_eq!(
            first.labels_cleared, 0,
            "the drain's clear wrote the marker"
        );
        assert_eq!(
            tracker.cleared.lock().await.len(),
            1,
            "cleared exactly once"
        );
        let marked = store.claim(&claim.claim_id).await.unwrap().unwrap();
        assert_eq!(marked.state, fabro_work::ClaimState::AwaitingMerge);
        assert!(marked.label_cleared_at.is_some(), "the clear marker is set");

        for _ in 0..3 {
            let report = run_pass(&state).await;
            assert_eq!(
                report.labels_cleared, 0,
                "a recorded clear is never repeated"
            );
        }
        assert_eq!(
            tracker.cleared.lock().await.len(),
            1,
            "three further passes cost no forge call"
        );
    }

    /// Label GC runs once when the project has no record of a previous
    /// run, then only when a clear was recorded since (or an hour
    /// elapsed) — never per pass.
    #[tokio::test]
    async fn label_gc_runs_once_then_only_after_a_clear_or_an_hour() {
        let tracker = Arc::new(ScriptedTracker::default());
        let (state, store) = state_with(Arc::clone(&tracker)).await;
        let claim = granted_claim(&store, "denkhaus/work#1857d").await;

        run_pass(&state).await;
        assert_eq!(gc_runs(&tracker), 1, "the first pass collects once");

        for _ in 0..3 {
            run_pass(&state).await;
        }
        assert_eq!(
            gc_runs(&tracker),
            1,
            "no clear, no hour: label GC stays off the forge"
        );

        // A clear recorded since the last GC (a write-through door's
        // marker): the next pass collects.
        sqlx::query("UPDATE work_claims SET label_cleared_at_ms = ? WHERE claim_id = ?")
            .bind(Utc::now().timestamp_millis())
            .bind(&claim.claim_id)
            .execute(&state.db_pool)
            .await
            .expect("record a clear");
        run_pass(&state).await;
        assert_eq!(
            gc_runs(&tracker),
            2,
            "a recorded clear triggers the collection"
        );

        run_pass(&state).await;
        assert_eq!(
            gc_runs(&tracker),
            2,
            "the clear was collected: silence again"
        );

        // An hour since the last collection: the periodic sweep runs.
        let hour_ago = Utc::now() - LABEL_GC_INTERVAL - Duration::minutes(1);
        state.work_label_gc.record_success("fabro", hour_ago);
        run_pass(&state).await;
        assert_eq!(gc_runs(&tracker), 3, "the hourly collection ran");

        // A failed collection retries after the short retry window, not
        // on the next pass and not after an hour.
        state.work_label_gc.record_failure("fabro", Utc::now());
        run_pass(&state).await;
        assert_eq!(
            gc_runs(&tracker),
            3,
            "a failed collection waits out its retry"
        );
    }

    /// Seed one terminal run projection, optionally carrying a pull
    /// request link with an observed state.
    async fn seed_projection(
        state: &AppState,
        run_id: fabro_types::RunId,
        title: &str,
        pr: Option<(&str, Option<fabro_types::PullRequestState>)>,
    ) {
        let mut projection = fabro_types::RunProjection::new(
            title.to_string(),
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
        projection.status = fabro_types::RunStatus::Failed {
            reason: fabro_types::FailureReason::WorkflowError,
        };
        if let Some((url, pr_state)) = pr {
            let (owner, repo, number) = parse_pr_url(url);
            projection.pull_request = Some(fabro_types::PullRequestLink {
                owner,
                repo,
                number,
                state: pr_state,
                merge_commit_sha: None,
            });
        }
        let pool = state.stores.run_summaries.pool();
        let mut tx = pool.begin().await.expect("seed tx");
        fabro_store::RunSummaryStore::write_petri_run_row_on_connection(
            &mut tx,
            &run_id,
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
        .bind(run_id.to_string())
        .bind(projection_json)
        .execute(&mut *tx)
        .await
        .expect("projection row seed");
        tx.commit().await.expect("seed commit");
    }

    /// Append one orchestration verdict record for the run.
    async fn append_verdict(
        state: &AppState,
        run_id: &fabro_types::RunId,
        field: fabro_types::OrchestrationField,
        verdict: fabro_types::OrchestrationVerdict,
    ) {
        state
            .stores
            .run_summaries
            .platform_records()
            .append(
                run_id,
                &fabro_store::platform_records::PlatformRecord::RunOrchestration(
                    fabro_store::platform_records::RunOrchestrationRecord {
                        field,
                        verdict,
                        by_run: None,
                    },
                ),
                None,
            )
            .await
            .expect("verdict seed");
    }

    /// Split a GitHub PR html url into its link parts (test URLs only).
    fn parse_pr_url(url: &str) -> (String, String, u64) {
        let rest = url
            .strip_prefix("https://github.com/")
            .expect("a github pr url");
        let (owner_repo, number) = rest.split_once("/pull/").expect("a pull path");
        let (owner, repo) = owner_repo.split_once('/').expect("owner/repo");
        (
            owner.to_string(),
            repo.to_string(),
            number.parse().expect("a pr number"),
        )
    }

    #[tokio::test]
    async fn a_pass_drains_the_outbox_and_projects_live_claims() {
        let tracker = Arc::new(ScriptedTracker::default());
        let (state, store) = state_with(Arc::clone(&tracker)).await;
        let run_id = fabro_types::RunId::new();
        let granted = store
            .grant(&fabro_work::GrantRequest {
                project_id: "fabro".to_string(),
                item_key: "denkhaus/work#7".to_string(),
                run_id,
                lane: "loop".to_string(),
            })
            .await
            .expect("grant");
        let fabro_work::GrantOutcome::Granted(claim) = granted else {
            panic!("grant wins");
        };
        // Simulate the failed projection: the outbox holds the retry.
        let due_before = store
            .due(Utc::now() + Duration::seconds(1), 10)
            .await
            .unwrap();
        assert_eq!(due_before.len(), 1);

        let report = run_pass(&state).await;
        assert_eq!(report.outbox_applied, 1);
        assert!(
            store
                .due(Utc::now() + Duration::minutes(10), 10)
                .await
                .unwrap()
                .is_empty()
        );

        let claims = tracker.claims.lock().await;
        assert!(
            claims
                .iter()
                .any(|(item, run)| item == "denkhaus/work#7" && run == &claim.run_id.to_string())
        );
        // The DB-first claim survives with its projection healed.
        assert_eq!(
            store.claim(&claim.claim_id).await.unwrap().unwrap().state,
            fabro_work::ClaimState::Granted
        );
    }

    #[tokio::test]
    async fn a_missing_run_releases_its_claim_only_after_the_grace_window() {
        let tracker = Arc::new(ScriptedTracker::default());
        let (state, store) = state_with(Arc::clone(&tracker)).await;
        let run_id = fabro_types::RunId::new();
        let granted = store
            .grant(&fabro_work::GrantRequest {
                project_id: "fabro".to_string(),
                item_key: "denkhaus/work#8".to_string(),
                run_id,
                lane: "loop".to_string(),
            })
            .await
            .expect("grant");
        let fabro_work::GrantOutcome::Granted(claim) = granted else {
            panic!("grant wins");
        };

        // Fresh claim: the pass must NOT release (grace window).
        let report = run_pass(&state).await;
        assert_eq!(report.orphans_released, 0);
        assert_eq!(
            store.claim(&claim.claim_id).await.unwrap().unwrap().state,
            fabro_work::ClaimState::Granted
        );

        // Age it past the grace window: the pass releases the orphan.
        let old = (Utc::now() - Duration::minutes(31)).timestamp_millis();
        sqlx::query("UPDATE work_claims SET updated_at_ms = ? WHERE claim_id = ?")
            .bind(old)
            .bind(&claim.claim_id)
            .execute(&state.db_pool)
            .await
            .expect("age the claim");

        let report = run_pass(&state).await;
        assert_eq!(report.orphans_released, 1);
        let released = store.claim(&claim.claim_id).await.unwrap().unwrap();
        assert_eq!(released.state, fabro_work::ClaimState::Released);
        assert_eq!(
            released.release_reason.as_deref(),
            Some("orphan: run record gone")
        );
    }

    // Fabro-ba22 regression: transition enqueues carry no item_key (only
    // claim_id + run_id + state) — the payload-only dispatch used to
    // complete them as "unknown outbox kind" without any tracker call.
    // The claim row is the authority: its CURRENT state names the op.
    #[tokio::test]
    async fn transition_shaped_outbox_entries_heal_from_the_claim_row() {
        let tracker = Arc::new(ScriptedTracker::default());
        let (state, store) = state_with(Arc::clone(&tracker)).await;
        let run_id = fabro_types::RunId::new();
        let granted = store
            .grant(&fabro_work::GrantRequest {
                project_id: "fabro".to_string(),
                item_key: "denkhaus/work#9".to_string(),
                run_id,
                lane: "loop".to_string(),
            })
            .await
            .expect("grant");
        let fabro_work::GrantOutcome::Granted(claim) = granted else {
            panic!("grant wins");
        };
        // The grant entry drains first (payload carries item_key).
        drain_outbox(
            &state,
            &store.projects().await.unwrap()[0],
            tracker.as_ref(),
        )
        .await;
        tracker.claims.lock().await.clear();

        // Activate: the transition enqueues claim.projected WITHOUT
        // item_key — the shape the old dispatch dropped as unknown.
        store.activate(&claim.claim_id).await.expect("activate");
        let due = store
            .due(Utc::now() + Duration::seconds(1), 10)
            .await
            .unwrap();
        assert_eq!(due.len(), 1);
        assert!(
            due[0].payload.get("item_key").is_none(),
            "transition payload must not need item_key: {:?}",
            due[0].payload
        );
        // The grant's drain marked the claim; take the marker off so the
        // transition entry has a fact to prove and must heal from the
        // claim row (a marked row completes without a forge call,
        // denkhaus/work#1857).
        set_projection_marker(&state, &claim.claim_id, None).await;

        let applied = drain_outbox(
            &state,
            &store.projects().await.unwrap()[0],
            tracker.as_ref(),
        )
        .await;
        assert_eq!(applied, 1);
        assert!(
            store
                .due(Utc::now() + Duration::minutes(10), 10)
                .await
                .unwrap()
                .is_empty(),
            "entry completed"
        );
        let claims = tracker.claims.lock().await;
        assert!(
            claims
                .iter()
                .any(|(item, run)| item == "denkhaus/work#9" && run == &run_id.to_string()),
            "the tracker saw the projection: {claims:?}"
        );
    }

    // The seed's pin: a projection that fails once retries with backoff
    // and heals on the next drain.
    #[tokio::test]
    async fn a_failed_projection_retries_with_backoff_and_heals() {
        let tracker = Arc::new(ScriptedTracker::default());
        tracker
            .fail_project_claim_once
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let (state, store) = state_with(Arc::clone(&tracker)).await;
        let run_id = fabro_types::RunId::new();
        let granted = store
            .grant(&fabro_work::GrantRequest {
                project_id: "fabro".to_string(),
                item_key: "denkhaus/work#10".to_string(),
                run_id,
                lane: "loop".to_string(),
            })
            .await
            .expect("grant");
        let fabro_work::GrantOutcome::Granted(claim) = granted else {
            panic!("grant wins");
        };
        let project = &store.projects().await.unwrap()[0];

        // First drain: the scripted failure fails the entry (backoff,
        // not completion).
        let applied = drain_outbox(&state, project, tracker.as_ref()).await;
        assert_eq!(applied, 0, "nothing applied on failure");
        assert!(tracker.claims.lock().await.is_empty(), "no label was set");
        let entry = store
            .outbox_entry(
                &store
                    .due(Utc::now() + Duration::minutes(10), 10)
                    .await
                    .unwrap()[0]
                    .id,
            )
            .await
            .unwrap()
            .expect("entry survives the failure");
        assert_eq!(entry.attempts, 1);
        assert_eq!(
            entry.last_error.as_deref(),
            Some("scripted projection failure")
        );

        // Fast-forward the backoff window, then drain again: heals.
        sqlx::query("UPDATE work_outbox SET next_attempt_at_ms = ? WHERE id = ?")
            .bind((Utc::now() - Duration::seconds(1)).timestamp_millis())
            .bind(&entry.id)
            .execute(&state.db_pool)
            .await
            .expect("force the retry due");
        let applied = drain_outbox(&state, project, tracker.as_ref()).await;
        assert_eq!(applied, 1);
        let claims = tracker.claims.lock().await;
        assert!(
            claims
                .iter()
                .any(|(item, run)| item == "denkhaus/work#10" && run == &claim.run_id.to_string()),
            "the label healed after the retry: {claims:?}"
        );
        assert!(
            store
                .due(Utc::now() + Duration::minutes(10), 10)
                .await
                .unwrap()
                .is_empty(),
            "outbox drained"
        );
    }

    // ── The publish-strand arm (denkhaus/work#1952) ────────────────────

    /// The app state for the publish pins: the scripted tracker plus the
    /// server's GitHub token, so the sweep mints a push token the way
    /// production does. Static tokens resolve against any origin, which
    /// is what the local bare repositories rely on.
    async fn publish_state_with_token(
        tracker: Arc<ScriptedTracker>,
        token: &str,
    ) -> (Arc<AppState>, fabro_work::WorkStore) {
        let state = TestAppStateBuilder::new()
            .vault_entries([(fabro_static::EnvVars::GITHUB_TOKEN, token)])
            .work_tracker(tracker as Arc<dyn fabro_work::TrackerProvider>)
            .build();
        let store = fabro_work::WorkStore::new(state.db_pool.clone());
        store
            .upsert_project(&fabro_work::WorkProject {
                project_id:               "fabro".to_string(),
                display_name:             "Fabro".to_string(),
                tracker_provider:         "github".to_string(),
                tracker_repo:             "denkhaus/work".to_string(),
                target_repo:              None,
                project_label:            "project:fabro".to_string(),
                lane_labels:              [("loop".to_string(), "lane:loop".to_string())]
                    .into_iter()
                    .collect(),
                claim_label_prefix:       "fabro:run:".to_string(),
                claim_comment_enabled:    false,
                backpressure_open_pr_cap: 0,
            })
            .await
            .expect("project upserts");
        (state, store)
    }

    /// The publish state with a working static token.
    async fn publish_state(
        tracker: Arc<ScriptedTracker>,
    ) -> (Arc<AppState>, fabro_work::WorkStore) {
        publish_state_with_token(tracker, "test-publish-pat").await
    }

    /// The publish state whose credential resolution always fails (an
    /// installation-scoped token cannot serve as a static one): every
    /// re-drive fails fast at the mint, which drives the breaker's
    /// repeated-failure arms without any git.
    async fn publish_state_invalid_token(
        tracker: Arc<ScriptedTracker>,
    ) -> (Arc<AppState>, fabro_work::WorkStore) {
        publish_state_with_token(tracker, "ghs_test-expiring-installation-token").await
    }

    /// The snapshot repository under the run's scratch holding one
    /// commit: the work the publish pushes. Returns the commit's sha.
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture arrangement; the code under test uses tokio"
    )]
    fn snapshot_with_commit(snapshots: &Path, work: &Path) -> String {
        std::fs::create_dir_all(snapshots).expect("snapshots dir created");
        fixture_git(snapshots, &["init", "--bare", "-q", "holding.git"]);
        std::fs::create_dir_all(work).expect("work dir created");
        fixture_git(work, &["init", "-q", "-b", "main"]);
        std::fs::write(work.join("answer.txt"), "42").expect("fixture writes");
        fixture_git(work, &["add", "."]);
        fixture_git(work, &["commit", "-q", "-m", "the final commit"]);
        fixture_git(work, &[
            "push",
            "-q",
            snapshots.join("holding.git").to_string_lossy().as_ref(),
            "main",
        ]);
        fixture_git(work, &["rev-parse", "HEAD"])
    }

    /// Seed one terminal-SUCCESS run wired for a publish push, already
    /// carrying its run-branch record and the failed publish outcome the
    /// first drive left behind: the stranded shape the arm sweeps.
    async fn seed_stranded_run(
        state: &AppState,
        run_id: fabro_types::RunId,
        origin_url: &str,
        run_branch: &str,
        head_sha: &str,
        first_error: &str,
    ) {
        let mut spec = fabro_types::RunSpec {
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
            git: Some(fabro_types::GitContext {
                origin_url: origin_url.to_string(),
                branch:     "main".to_string(),
                sha:        None,
                dirty:      fabro_types::DirtyStatus::Clean,
            }),
            fork_source_ref: None,
            admission: fabro_types::PetriAdmission::default(),
        };
        spec.settings.run.run_branch.push = true;
        let mut projection =
            fabro_types::RunProjection::new("stranded run".to_string(), spec, chrono::Utc::now());
        projection.status = fabro_types::RunStatus::Succeeded {
            reason: fabro_types::SuccessReason::Completed,
        };
        projection.start = Some(fabro_types::StartRecord {
            start_time: chrono::Utc::now(),
            run_branch: Some(run_branch.to_string()),
            base_sha:   Some("base".to_string()),
        });
        projection.conclusion = Some(fabro_types::Conclusion {
            timestamp:            chrono::Utc::now(),
            status:               fabro_types::outcome::StageOutcome::Succeeded,
            timing:               fabro_types::RunTiming::wall_only(1_000),
            failure:              None,
            final_git_commit_sha: Some(head_sha.to_string()),
            stages:               Vec::new(),
            usage:                None,
            total_retries:        0,
            diff:                 fabro_types::RunDiff {
                patch:   Some("diff --git a/x b/x".to_string()),
                summary: None,
            },
        });
        let pool = state.stores.run_summaries.pool();
        let mut tx = pool.begin().await.expect("seed tx");
        fabro_store::RunSummaryStore::write_petri_run_row_on_connection(
            &mut tx,
            &run_id,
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
        .bind(run_id.to_string())
        .bind(projection_json)
        .execute(&mut *tx)
        .await
        .expect("projection row seed");
        tx.commit().await.expect("seed commit");

        let records = state.stores.run_summaries.platform_records();
        records
            .append(
                &run_id,
                &fabro_store::platform_records::PlatformRecord::RunBranch(
                    fabro_store::platform_records::RunBranchRecord {
                        run_branch: Some(run_branch.to_string()),
                        base_sha:   Some("base".to_string()),
                        workspace:  None,
                    },
                ),
                None,
            )
            .await
            .expect("run branch record seed");
        records
            .append(
                &run_id,
                &fabro_store::platform_records::PlatformRecord::RunBranchPublished(
                    fabro_store::platform_records::RunBranchPublishedRecord {
                        run_branch: run_branch.to_string(),
                        head_sha:   head_sha.to_string(),
                        outcome:
                            fabro_store::platform_records::RunBranchPublishOutcome::Failed {
                                error: first_error.to_string(),
                            },
                    },
                ),
                None,
            )
            .await
            .expect("failed publish record seed");
    }

    /// The run's stored records of one kind, oldest first.
    async fn records_of_kind(
        state: &AppState,
        run_id: &fabro_types::RunId,
        kind: fabro_store::platform_records::PlatformRecordKind,
    ) -> Vec<StoredPlatformRecord> {
        state
            .stores
            .run_summaries
            .platform_records()
            .read_kind(run_id, kind)
            .await
            .expect("records read")
    }

    /// The run's committed projection, settled.
    async fn projection_of(
        state: &AppState,
        run_id: fabro_types::RunId,
    ) -> std::sync::Arc<fabro_store::RunProjection> {
        crate::server::run_records::projection(state, run_id)
            .await
            .expect("projection read")
            .expect("the run projects")
    }

    /// Plant the durable state the breaker's flip leaves behind: the
    /// `publish_sweep` blocked lifecycle record, folded by the projector
    /// onto the run (the tests exercise the resume arms from exactly the
    /// state a real flip produces).
    async fn seed_publish_park(
        state: &AppState,
        run_id: fabro_types::RunId,
        run_branch: &str,
        cause: &str,
    ) {
        let mut record = fabro_store::platform_records::RunLifecycleRecord::new(
            fabro_store::platform_records::RunLifecycleKind::Blocked,
        );
        record.status = Some(fabro_types::RunStatus::Blocked {
            blocked_reason: fabro_types::BlockedReason::Parked,
        });
        record.reason = Some(format!(
            "the run branch {run_branch} could not be published after 3 re-drives: {cause}"
        ));
        record.source = Some("publish_sweep".to_string());
        crate::server::run_records::lifecycle(state, run_id, record)
            .await
            .expect("flip record seed");
    }

    /// THE REPUBLISH PIN (denkhaus/work#1952): a terminal-success run
    /// with a run-branch record whose origin branch is missing gets
    /// re-published by the pass — the final commit lands on the origin
    /// under the run branch, the outcome record settles the debt, and
    /// the strand is named on the run's stream.
    #[tokio::test]
    async fn a_stranded_run_gets_republished_by_the_pass() {
        let tracker = Arc::new(ScriptedTracker::default());
        let (state, _store) = publish_state(tracker).await;
        let dir = tempfile::tempdir().unwrap();
        let origin = bare_origin(dir.path());
        let run_id = fabro_types::RunId::new();
        let run_branch = format!("fabro/run/{run_id}");
        let head = snapshot_with_commit(
            &crate::server::run_publish::snapshots_dir(&state, &run_id),
            &dir.path().join("work"),
        );
        seed_stranded_run(
            &state,
            run_id,
            &origin.to_string_lossy(),
            &run_branch,
            &head,
            "git push failed (exit 1): the first drive gave up",
        )
        .await;
        assert_eq!(origin_head(&origin, &run_branch), None, "the strand holds");

        let report = run_pass(&state).await;

        assert_eq!(
            report.publish_stranded, 1,
            "the arm names the unpublished run"
        );
        assert_eq!(report.publishes_redriven, 1, "the arm re-drove the publish");
        assert_eq!(
            origin_head(&origin, &run_branch),
            Some(head),
            "the final commit landed on the origin under the run branch"
        );
        let published = records_of_kind(
            &state,
            &run_id,
            fabro_store::platform_records::PlatformRecordKind::RunBranchPublished,
        )
        .await;
        assert!(matches!(
            published.last().expect("an outcome record").record,
            fabro_store::platform_records::PlatformRecord::RunBranchPublished(ref record)
                if record.outcome == fabro_store::platform_records::RunBranchPublishOutcome::Published
        ));
        let notices = records_of_kind(
            &state,
            &run_id,
            fabro_store::platform_records::PlatformRecordKind::RunNotice,
        )
        .await;
        assert_eq!(
            notices.len(),
            1,
            "the strand is named once, even when the same pass heals it"
        );
        assert!(matches!(
            &notices[0].record,
            fabro_store::platform_records::PlatformRecord::RunNotice(notice)
                if notice.code == fabro_types::RunNoticeCode::PublishStranded.to_string()
        ));
        let projection = projection_of(&state, run_id).await;
        assert_eq!(
            projection.status,
            fabro_types::RunStatus::Succeeded {
                reason: fabro_types::SuccessReason::Completed,
            },
            "a re-published run is not parked"
        );
        assert_eq!(report.publishes_parked, 0);
    }

    /// THE EPISODE PIN (denkhaus/work#1952, review round 2): the strand
    /// notice is once per EPISODE, not once per lifetime — a heal resets
    /// the marker, so a run that strands again after a healed publish
    /// warns again on its stream.
    #[tokio::test]
    async fn a_restranded_run_warns_again_after_a_heal() {
        let tracker = Arc::new(ScriptedTracker::default());
        let (state, _store) = publish_state(tracker).await;
        let dir = tempfile::tempdir().unwrap();
        let origin = bare_origin(dir.path());
        let run_id = fabro_types::RunId::new();
        let run_branch = format!("fabro/run/{run_id}");
        let head = snapshot_with_commit(
            &crate::server::run_publish::snapshots_dir(&state, &run_id),
            &dir.path().join("work"),
        );
        seed_stranded_run(
            &state,
            run_id,
            &origin.to_string_lossy(),
            &run_branch,
            &head,
            "git push failed (exit 1): the first episode",
        )
        .await;

        // Episode one: the pass heals the strand and names it once.
        let first = run_pass(&state).await;
        assert_eq!(first.publishes_redriven, 1);
        let notices = records_of_kind(
            &state,
            &run_id,
            fabro_store::platform_records::PlatformRecordKind::RunNotice,
        )
        .await;
        assert_eq!(notices.len(), 1, "episode one is named once");

        // The forge loses the branch again, and the latest publish
        // outcome is a failure once more: a fresh episode.
        delete_origin_branch(&origin, &run_branch);
        state
            .stores
            .run_summaries
            .platform_records()
            .append(
                &run_id,
                &fabro_store::platform_records::PlatformRecord::RunBranchPublished(
                    fabro_store::platform_records::RunBranchPublishedRecord {
                        run_branch: run_branch.clone(),
                        head_sha:   head.clone(),
                        outcome:
                            fabro_store::platform_records::RunBranchPublishOutcome::Failed {
                                error: "git push failed (exit 1): the forge stumbled again"
                                    .to_string(),
                            },
                    },
                ),
                None,
            )
            .await
            .expect("failed outcome seed");

        // Episode two: the pass re-drives AND warns again.
        let second = run_pass(&state).await;
        assert_eq!(second.publishes_redriven, 1, "the second episode re-drives");
        let notices = records_of_kind(
            &state,
            &run_id,
            fabro_store::platform_records::PlatformRecordKind::RunNotice,
        )
        .await;
        assert_eq!(
            notices.len(),
            2,
            "a re-strand after a heal names the strand again"
        );
        let fabro_store::platform_records::PlatformRecord::RunNotice(second_notice) =
            &notices[1].record
        else {
            panic!("the episode-two notice is a run.notice record");
        };
        assert!(
            second_notice.message.contains("the forge stumbled again"),
            "the second notice quotes the new episode's cause: {}",
            second_notice.message
        );
    }

    /// THE BLOCKED FLIP PIN (denkhaus/work#1952): a strand whose
    /// re-drives keep failing opens the breaker on the third failure —
    /// the run flips to the publish park (`Blocked { parked }`, the
    /// failure as the cause) so the blocked column carries it. The
    /// failing re-drive here is the credential failure — the same
    /// breaker any publish failure counts on — so the drives are fast.
    /// The parked run then waits out the low cadence: a pass that is
    /// not due touches nothing.
    #[tokio::test]
    async fn a_repeatedly_failing_republish_flips_the_run_to_the_publish_park() {
        let tracker = Arc::new(ScriptedTracker::default());
        let (state, _store) = publish_state_invalid_token(tracker).await;
        let dir = tempfile::tempdir().unwrap();
        let origin = bare_origin(dir.path());
        let run_id = fabro_types::RunId::new();
        let run_branch = format!("fabro/run/{run_id}");
        let head = snapshot_with_commit(
            &crate::server::run_publish::snapshots_dir(&state, &run_id),
            &dir.path().join("work"),
        );
        seed_stranded_run(
            &state,
            run_id,
            &origin.to_string_lossy(),
            &run_branch,
            &head,
            "git push failed (exit 1): the first drive gave up",
        )
        .await;

        let first = run_pass(&state).await;
        assert_eq!(
            first.publishes_parked, 0,
            "the breaker holds for one failure"
        );
        let second = run_pass(&state).await;
        assert_eq!(second.publishes_parked, 0, "and for the second");

        let third = run_pass(&state).await;
        assert_eq!(
            third.publishes_parked, 1,
            "the third failure opens the breaker"
        );
        let projection = projection_of(&state, run_id).await;
        assert_eq!(
            projection.status,
            fabro_types::RunStatus::Blocked {
                blocked_reason: fabro_types::BlockedReason::Parked,
            },
            "the run stands in the publish park"
        );
        let flips = records_of_kind(
            &state,
            &run_id,
            fabro_store::platform_records::PlatformRecordKind::RunLifecycle,
        )
        .await
        .into_iter()
        .filter(|stored| {
            matches!(
                &stored.record,
                fabro_store::platform_records::PlatformRecord::RunLifecycle(record)
                    if record.source.as_deref() == Some("publish_sweep")
            )
        })
        .collect::<Vec<_>>();
        assert_eq!(flips.len(), 1, "the flip is one record");
        let fabro_store::platform_records::PlatformRecord::RunLifecycle(flip) = &flips[0].record
        else {
            panic!("the flip is a lifecycle record");
        };
        assert_eq!(
            flip.transition,
            fabro_store::platform_records::RunLifecycleKind::Blocked
        );
        assert!(
            flip.reason
                .as_deref()
                .is_some_and(|reason| reason.contains("re-drives")),
            "the flip names the publish failure as the cause"
        );

        // The parked run waits out the low cadence: a not-due pass
        // changes nothing.
        let records_before = records_of_kind(
            &state,
            &run_id,
            fabro_store::platform_records::PlatformRecordKind::RunBranchPublished,
        )
        .await
        .len();
        let fourth = run_pass(&state).await;
        assert_eq!(
            fourth.publishes_redriven + fourth.publishes_parked + fourth.publishes_resumed,
            0,
            "the parked run's re-drive is not due yet"
        );
        assert_eq!(
            records_of_kind(
                &state,
                &run_id,
                fabro_store::platform_records::PlatformRecordKind::RunBranchPublished,
            )
            .await
            .len(),
            records_before,
            "the not-due pass appended nothing"
        );
        let projection = projection_of(&state, run_id).await;
        assert_eq!(
            projection.status,
            fabro_types::RunStatus::Blocked {
                blocked_reason: fabro_types::BlockedReason::Parked,
            },
            "the park holds across the idle pass"
        );
    }

    /// THE RESUME PIN (denkhaus/work#1952): a publish park is
    /// resumable — once the origin accepts pushes again, the parked
    /// run's re-drive lands the branch and restores the succeeded
    /// verdict the park deferred, through the publish channel.
    #[tokio::test]
    async fn a_publish_parked_run_resumes_to_succeeded_when_the_republish_lands() {
        let tracker = Arc::new(ScriptedTracker::default());
        let (state, _store) = publish_state(tracker).await;
        let dir = tempfile::tempdir().unwrap();
        let origin = bare_origin(dir.path());
        rejecting_hook(&origin, "reject: the forge refuses this push");
        let run_id = fabro_types::RunId::new();
        let run_branch = format!("fabro/run/{run_id}");
        let head = snapshot_with_commit(
            &crate::server::run_publish::snapshots_dir(&state, &run_id),
            &dir.path().join("work"),
        );
        seed_stranded_run(
            &state,
            run_id,
            &origin.to_string_lossy(),
            &run_branch,
            &head,
            "git push failed (exit 1): the first drive gave up",
        )
        .await;
        seed_publish_park(&state, run_id, &run_branch, "the forge refuses this push").await;
        assert!(matches!(
            projection_of(&state, run_id).await.status,
            fabro_types::RunStatus::Blocked {
                blocked_reason: fabro_types::BlockedReason::Parked,
            }
        ));

        // The forge recovers: pushes are accepted again, and the parked
        // run's re-drive comes due (a fresh process is due at once).
        std::fs::remove_file(origin.join("hooks").join("pre-receive")).expect("hook removed");
        let report = run_pass(&state).await;

        assert_eq!(
            report.publishes_redriven, 1,
            "the due re-drive ran for the parked run"
        );
        assert_eq!(report.publishes_resumed, 1, "the run resumed");
        assert_eq!(
            origin_head(&origin, &run_branch),
            Some(head),
            "the re-drive landed the branch"
        );
        let projection = projection_of(&state, run_id).await;
        assert_eq!(
            projection.status,
            fabro_types::RunStatus::Succeeded {
                reason: fabro_types::SuccessReason::Completed,
            },
            "the publish park resumed to the succeeded verdict"
        );
    }

    /// The out-of-band bridge (work#1459's recovery): a publish-parked
    /// run whose origin branch already carries the expected head — a
    /// human pushed it by hand — gets its debt settled and its park
    /// resumed without a second push.
    #[tokio::test]
    async fn an_origin_branch_a_human_healed_settles_the_record_and_resumes_the_park() {
        let tracker = Arc::new(ScriptedTracker::default());
        let (state, _store) = publish_state(tracker).await;
        let dir = tempfile::tempdir().unwrap();
        let origin = bare_origin(dir.path());
        let run_id = fabro_types::RunId::new();
        let run_branch = format!("fabro/run/{run_id}");
        let snapshots = crate::server::run_publish::snapshots_dir(&state, &run_id);
        let work = dir.path().join("work");
        let head = snapshot_with_commit(&snapshots, &work);
        seed_stranded_run(
            &state,
            run_id,
            &origin.to_string_lossy(),
            &run_branch,
            &head,
            "git push failed (exit 1): the first drive gave up",
        )
        .await;
        seed_publish_park(&state, run_id, &run_branch, "the forge refuses this push").await;

        // The human bridge: the branch lands on the origin by hand.
        fixture_git(&work, &[
            "push",
            "-q",
            origin.to_string_lossy().as_ref(),
            &format!("{head}:refs/heads/{run_branch}"),
        ]);
        let report = run_pass(&state).await;

        assert_eq!(
            report.publishes_redriven, 1,
            "the healed branch settles the run"
        );
        assert_eq!(report.publishes_resumed, 1, "the park resumed");
        let projection = projection_of(&state, run_id).await;
        assert_eq!(
            projection.status,
            fabro_types::RunStatus::Succeeded {
                reason: fabro_types::SuccessReason::Completed,
            },
            "the park resumed to the succeeded verdict"
        );
        let published = records_of_kind(
            &state,
            &run_id,
            fabro_store::platform_records::PlatformRecordKind::RunBranchPublished,
        )
        .await;
        assert!(matches!(
            published.last().expect("an outcome record").record,
            fabro_store::platform_records::PlatformRecord::RunBranchPublished(ref record)
                if record.outcome == fabro_store::platform_records::RunBranchPublishOutcome::Published
        ));
    }
}
