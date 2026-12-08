//! Fork-only bounded-work supervisor tests (denkhaus/work#1458): the
//! queue's dedup/order/bound contract (carried over from the two
//! supervisor modules it replaced), the worker-failure retry cap pinned
//! ONCE red-first, and the periodic sidecar's fail-open contract.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use chrono::{DateTime, Utc};
use fabro_types::RunId;
use tokio_util::sync::CancellationToken;

use super::fork_bounded_work_supervisor::{
    BoundedWorkConfig, BoundedWorkQueue, BoundedWorkSupervisor, ScanFn, SidecarPass, WorkerFn,
    run_bounded_work_supervisor, run_periodic_sidecar,
};

fn dt(value: &str) -> DateTime<Utc> {
    value.parse().expect("test timestamp should parse")
}

/// Carried over verbatim from `pull_request_supervisor.rs` (the
/// requested-at ordering lane): the queue deduplicates, orders by
/// enqueue time with run-id tie-breaks, and bounds the backlog.
#[test]
fn pull_request_creation_queue_deduplicates_orders_and_bounds_work() {
    let requested_at = dt("2026-08-31T12:00:00Z");
    let earlier = requested_at - chrono::Duration::seconds(1);
    let tied_low = RunId::new();
    let tied_high = RunId::new();
    let (tied_low, tied_high) = if tied_low < tied_high {
        (tied_low, tied_high)
    } else {
        (tied_high, tied_low)
    };
    let oldest = RunId::new();
    let overflow = RunId::new();
    let mut queue = BoundedWorkQueue::new(3);

    assert!(queue.push(tied_high, requested_at));
    assert!(queue.push(oldest, earlier));
    assert!(queue.push(tied_low, requested_at));
    assert!(!queue.push(tied_high, requested_at));
    assert!(!queue.push(overflow, requested_at));
    assert_eq!(queue.len(), 3);
    assert_eq!(queue.pop(), Some(oldest));
    assert_eq!(queue.pop(), Some(tied_low));
    assert_eq!(queue.pop(), Some(tied_high));
    assert_eq!(queue.pop(), None);

    assert!(queue.push(overflow, requested_at));
    assert_eq!(queue.pop(), Some(overflow));
}

/// Carried over verbatim from `run_publish.rs` (the FIFO lane): equal
/// enqueue times fall back to run-id order, dedup and bounds hold.
#[test]
fn publish_queue_deduplicates_and_bounds() {
    let first = RunId::new();
    let second = RunId::new();
    let (first, second) = if first < second {
        (first, second)
    } else {
        (second, first)
    };
    let overflow = RunId::new();
    let now = Utc::now();
    let mut queue = BoundedWorkQueue::new(2);

    assert!(queue.push(first, now));
    assert!(!queue.push(first, now));
    assert!(queue.push(second, now));
    assert!(!queue.push(overflow, now));
    assert_eq!(queue.pop(), Some(first));
    assert_eq!(queue.pop(), Some(second));
    assert_eq!(queue.pop(), None);

    assert!(queue.push(overflow, now));
    assert_eq!(queue.pop(), Some(overflow));
}

/// The retry cap, pinned red-first (work#1458's named bug: "a worker
/// that cannot even record a durable outcome must not loop"): against a
/// worker that ALWAYS fails and a scan that always re-offers the run,
/// the supervisor dispatches exactly MAX_WORKER_FAILURES_PER_RUN
/// attempts and then refuses the next dispatch.
#[tokio::test]
async fn worker_failure_cap_refuses_the_dispatch_after_the_budget() {
    const CAP: usize = 3;
    let handle = Arc::new(BoundedWorkSupervisor::new(8));
    let shutdown = CancellationToken::new();
    let run_id = RunId::new();

    let attempts = Arc::new(AtomicUsize::new(0));
    let worker_attempts = Arc::clone(&attempts);
    let worker: WorkerFn = Arc::new(move |_run_id| {
        let attempts = Arc::clone(&worker_attempts);
        Box::pin(async move {
            attempts.fetch_add(1, Ordering::SeqCst);
            anyhow::bail!("scripted store failure: nothing durable was recorded")
        })
    });

    // The scan re-offers the run every pass, exactly like the real
    // recovery scans re-read the store for still-pending work.
    let scan_handle = Arc::clone(&handle);
    let scan: ScanFn = Arc::new(move |_active, _failures| {
        let handle = Arc::clone(&scan_handle);
        Box::pin(async move {
            handle.enqueue(run_id, Utc::now());
            Ok(())
        })
    });

    handle.enqueue(run_id, Utc::now());
    // The spawned loop owns its own Arc to the handle, exactly like the
    // production spawn sites own their Arc<AppState> and borrow the
    // handle field out of it.
    let task_handle = Arc::clone(&handle);
    let task_shutdown = shutdown.clone();
    let supervisor = tokio::spawn(async move {
        run_bounded_work_supervisor(
            task_shutdown,
            &task_handle,
            BoundedWorkConfig {
                concurrency:   4,
                scan_interval: Duration::from_millis(10),
            },
            "test_lane",
            scan,
            worker,
        )
        .await;
    });

    let reached_cap = tokio::time::timeout(Duration::from_secs(5), async {
        while attempts.load(Ordering::SeqCst) < CAP {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await;
    assert!(
        reached_cap.is_ok(),
        "the supervisor dispatched the capped budget of worker attempts"
    );

    // The scan keeps re-offering; the cap must keep refusing. Settle
    // well past one scan interval and re-assert the count.
    tokio::time::sleep(Duration::from_millis(150)).await;
    shutdown.cancel();
    supervisor.await.expect("the supervisor task joins cleanly");
    assert_eq!(
        attempts.load(Ordering::SeqCst),
        CAP,
        "the retry cap refused the dispatch after {CAP} worker failures"
    );
}

/// The periodic sidecar is fail-open: a pass that always fails never
/// panics, never stops the ticker, and the loop shuts down cleanly.
#[tokio::test]
async fn periodic_sidecar_fails_open_and_shuts_down() {
    let shutdown = CancellationToken::new();
    let passes = Arc::new(AtomicUsize::new(0));
    let pass_count = Arc::clone(&passes);
    let pass: SidecarPass = Arc::new(move |_now| {
        let passes = Arc::clone(&pass_count);
        Box::pin(async move {
            passes.fetch_add(1, Ordering::SeqCst);
            anyhow::bail!("scripted watchdog failure")
        })
    });

    let sidecar = tokio::spawn(run_periodic_sidecar(
        shutdown.clone(),
        "test_sidecar",
        Duration::from_millis(1),
        Duration::from_millis(5),
        pass,
    ));

    let ran = tokio::time::timeout(Duration::from_secs(5), async {
        while passes.load(Ordering::SeqCst) < 3 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await;
    assert!(ran.is_ok(), "the failing pass never stopped the ticker");

    shutdown.cancel();
    sidecar.await.expect("the sidecar task joins cleanly");
}
