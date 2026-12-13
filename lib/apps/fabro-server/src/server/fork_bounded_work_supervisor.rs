//! Fork-only bounded-work supervisor (denkhaus/work#1458, arch R1#2).
//!
//! One loop shape for every run-keyed background lane: a bounded,
//! deduplicated queue of `RunId`s, a `JoinSet` worker pool with
//! active/failure tracking, and a scan/notify/tick wake selection.
//! The pull request creation supervisor and the run publish supervisor
//! ride it (their domains — scan query and worker fn — are closures),
//! and the notice-only sidecars (stall, owner-park, status divergence
//! watchdogs) ride the [`run_periodic_sidecar`] sibling: startup delay +
//! ticker + fail-open pass.
//!
//! The worker-failure retry cap — a worker that cannot even record a
//! durable outcome must not loop — is declared ONCE here
//! ([`MAX_WORKER_FAILURES_PER_RUN`]) and pinned red-first in
//! `fork_bounded_work_supervisor_tests.rs`.
//!
//! The automation scheduler keeps its distinct
//! planner/gate/breaker shape (work#1458: do not force it in).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use fabro_store::KeyedMutex;
use fabro_types::RunId;
use tokio::sync::Notify;
use tokio::task::{self, JoinSet};
use tokio::time;
use tokio_util::sync::CancellationToken;
use tracing::warn;

/// Stop retrying a run after this many worker attempts that could not
/// even record a durable failure (store errors). Without a cap, such a
/// run would re-run the whole attempt — including the LLM call — on
/// every scan. Declared ONCE (work#1458): every lane that rides this
/// supervisor shares it.
pub(crate) const MAX_WORKER_FAILURES_PER_RUN: u32 = 3;

/// The bounded work queue: run ids waiting for a worker, deduplicated
/// (one entry per run) and bounded (a full queue refuses new work; the
/// scan re-offers what did not fit). Ordered by enqueue time, ties by
/// run id, so the pull request lane's requested-at ordering and the
/// publish lane's FIFO both hold.
pub(crate) struct BoundedWorkQueue {
    capacity: usize,
    ordered:  BTreeSet<(DateTime<Utc>, RunId)>,
    run_ids:  HashSet<RunId>,
}

impl BoundedWorkQueue {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            capacity,
            ordered: BTreeSet::new(),
            run_ids: HashSet::new(),
        }
    }

    pub(crate) fn push(&mut self, run_id: RunId, enqueued_at: DateTime<Utc>) -> bool {
        if self.ordered.len() >= self.capacity || !self.run_ids.insert(run_id) {
            return false;
        }
        self.ordered.insert((enqueued_at, run_id));
        true
    }

    pub(crate) fn pop(&mut self) -> Option<RunId> {
        let (_, run_id) = self.ordered.pop_first()?;
        self.run_ids.remove(&run_id);
        Some(run_id)
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.ordered.len()
    }
}

/// One supervisor lane's shared state: the queue, the wake-up notify,
/// the externally requestable scan flag, and the per-run lock that
/// serializes this lane's check-and-append against its other callers
/// (endpoints, sweeps). The notify/queue/lock triplet that used to leak
/// one set of AppState fields per lane lives here now (work#1458).
pub(crate) struct BoundedWorkSupervisor {
    queue:          Mutex<BoundedWorkQueue>,
    notify:         Notify,
    scan_requested: AtomicBool,
    locks:          KeyedMutex<RunId>,
}

impl BoundedWorkSupervisor {
    pub(crate) fn new(queue_capacity: usize) -> Self {
        Self {
            queue:          Mutex::new(BoundedWorkQueue::new(queue_capacity)),
            notify:         Notify::new(),
            scan_requested: AtomicBool::new(false),
            locks:          KeyedMutex::new(),
        }
    }

    /// Enqueue a run, ordered after everything already waiting. `false`
    /// when the run is already queued or the queue is full.
    pub(crate) fn enqueue(&self, run_id: RunId, enqueued_at: DateTime<Utc>) -> bool {
        self.queue
            .lock()
            .expect("bounded work queue lock poisoned")
            .push(run_id, enqueued_at)
    }

    fn pop(&self) -> Option<RunId> {
        self.queue
            .lock()
            .expect("bounded work queue lock poisoned")
            .pop()
    }

    /// Wake the supervisor's dispatch loop.
    pub(crate) fn notify(&self) {
        self.notify.notify_one();
    }

    /// Wake every waiting supervisor loop (shutdown path).
    pub(crate) fn notify_waiters(&self) {
        self.notify.notify_waiters();
    }

    /// Wake the supervisor AND ask it to re-run its scan on the next
    /// iteration (the publish lane's lagged-signal path).
    pub(crate) fn request_scan(&self) {
        self.scan_requested.store(true, Ordering::Release);
        self.notify.notify_one();
    }

    fn take_scan_requested(&self) -> bool {
        self.scan_requested.swap(false, Ordering::AcqRel)
    }

    fn notified(&self) -> impl Future<Output = ()> + '_ {
        self.notify.notified()
    }

    /// The per-run lock serializing this lane's check-and-append.
    pub(crate) fn locks(&self) -> &KeyedMutex<RunId> {
        &self.locks
    }
}

/// One lane's scan: read the store for candidates and enqueue what may
/// run. Borrows the supervisor's live bookkeeping so it skips runs
/// already active or past the retry cap.
pub(crate) type ScanFn = Arc<
    dyn for<'a> Fn(
            &'a HashMap<task::Id, RunId>,
            &'a HashMap<RunId, u32>,
        ) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send + 'a>>
        + Send
        + Sync,
>;

/// One lane's worker: the end-to-end attempt for one run. Brings its
/// own tracing span (the lane names its workers itself).
pub(crate) type WorkerFn =
    Arc<dyn Fn(RunId) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send>> + Send + Sync>;

/// The loop tuning of one lane.
pub(crate) struct BoundedWorkConfig {
    /// Workers in flight at once.
    pub(crate) concurrency:   usize,
    /// How often the scan re-reads the store for candidates.
    pub(crate) scan_interval: Duration,
}

/// Whether the supervisor may hand `run_id` to a worker right now: not
/// already being processed, and not past the store-failure retry cap
/// (the ONE cap, [`MAX_WORKER_FAILURES_PER_RUN`]).
pub(crate) fn can_dispatch(
    run_id: &RunId,
    active: &HashMap<task::Id, RunId>,
    failures: &HashMap<RunId, u32>,
) -> bool {
    !active.values().any(|active_id| active_id == run_id)
        && failures.get(run_id).copied().unwrap_or(0) < MAX_WORKER_FAILURES_PER_RUN
}

/// The shared supervisor loop: scan (interval or externally requested),
/// dispatch queued runs under a bounded `JoinSet`, track worker failures
/// per run, and shut down cleanly by draining the workers. `label` names
/// the lane in the warn logs.
pub(crate) async fn run_bounded_work_supervisor(
    shutdown: CancellationToken,
    handle: &BoundedWorkSupervisor,
    config: BoundedWorkConfig,
    label: &'static str,
    scan: ScanFn,
    worker: WorkerFn,
) {
    let mut workers = JoinSet::new();
    let mut active: HashMap<task::Id, RunId> = HashMap::new();
    let mut failures: HashMap<RunId, u32> = HashMap::new();
    let mut scan_requested = true;
    let mut scan_interval = time::interval(config.scan_interval);
    scan_interval.set_missed_tick_behavior(time::MissedTickBehavior::Delay);

    loop {
        scan_requested |= handle.take_scan_requested();
        if scan_requested {
            if let Err(error) = scan(&active, &failures).await {
                warn!(%error, label, "bounded work supervisor scan failed");
            }
            scan_requested = false;
        }

        while active.len() < config.concurrency {
            let Some(run_id) = handle.pop() else {
                break;
            };
            if !can_dispatch(&run_id, &active, &failures) {
                continue;
            }
            let worker = Arc::clone(&worker);
            let spawned = workers.spawn(async move { worker(run_id).await });
            active.insert(spawned.id(), run_id);
        }

        if shutdown.is_cancelled() {
            break;
        }

        tokio::select! {
            () = shutdown.cancelled() => break,
            () = handle.notified() => {},
            _ = scan_interval.tick() => scan_requested = true,
            // join_next_with_id is Ready(None) FOREVER once the JoinSet
            // is empty — an unguarded arm spins the whole loop without
            // a single await (fabro-629b). Park it while no worker runs.
            joined = workers.join_next_with_id(), if !active.is_empty() => {
                match joined {
                    Some(Ok((task_id, result))) => {
                        let run_id = active.remove(&task_id);
                        match (run_id, result) {
                            (Some(run_id), Ok(())) => {
                                failures.remove(&run_id);
                            }
                            (Some(run_id), Err(err)) => {
                                // Deliberately no immediate rescan: the
                                // run's work is still pending, and
                                // re-picking it now would retry the
                                // whole attempt in a tight loop. The
                                // next interval tick retries it — until
                                // the retry cap refuses the dispatch.
                                *failures.entry(run_id).or_default() += 1;
                                warn!(run_id = %run_id, error = %err, label, "bounded work supervisor worker failed");
                            }
                            (None, result) => {
                                warn!(?result, label, "bounded work supervisor worker finished without a tracked run id");
                            }
                        }
                    }
                    Some(Err(err)) => {
                        if let Some(run_id) = active.remove(&err.id()) {
                            *failures.entry(run_id).or_default() += 1;
                            warn!(run_id = %run_id, error = %err, label, "bounded work supervisor worker stopped unexpectedly");
                        } else {
                            warn!(error = %err, label, "bounded work supervisor worker stopped unexpectedly");
                        }
                    }
                    None => {},
                }
            }
        }
    }

    while let Some(joined) = workers.join_next().await {
        if let Err(err) = joined {
            warn!(error = %err, label, "bounded work supervisor worker stopped during shutdown");
        }
    }
}

/// One notice-only sidecar pass — the log line is the whole report, so
/// `Ok(())` promises no count the caller would have to ignore.
pub(crate) type SidecarPass = Arc<
    dyn Fn(DateTime<Utc>) -> Pin<Box<dyn Future<Output = anyhow::Result<()>> + Send>> + Send + Sync,
>;

/// The shared periodic sidecar: wait out the startup delay (boot-time
/// projections must not read as stalls), first pass, then a fixed
/// ticker — fail-open: a failing pass logs and waits for the next tick,
/// a sidecar must never disturb the server (work#1458, formerly the
/// stall/owner-park/status-divergence watchdog loops).
pub(crate) async fn run_periodic_sidecar(
    shutdown: CancellationToken,
    label: &'static str,
    startup_delay: Duration,
    interval: Duration,
    pass: SidecarPass,
) {
    tokio::select! {
        () = shutdown.cancelled() => return,
        () = time::sleep(startup_delay) => {
            sidecar_pass_logged(label, &pass).await;
        }
    }

    let mut ticker = time::interval(interval);
    ticker.set_missed_tick_behavior(time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            () = shutdown.cancelled() => break,
            _ = ticker.tick() => {
                sidecar_pass_logged(label, &pass).await;
            }
        }
    }
}

/// Fail-open wrapper: a failing pass logs and waits for the next tick.
async fn sidecar_pass_logged(label: &'static str, pass: &SidecarPass) {
    if let Err(error) = pass(Utc::now()).await {
        warn!(%error, label, "periodic sidecar pass failed");
    }
}
