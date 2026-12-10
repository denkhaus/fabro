//! Fork presence pin (denkhaus/work#2043): the checkout staging
//! workspaces under the temp dir are BOUNDED — a process-wide slot
//! semaphore serializes the parallel packs (default 2, the
//! `PETRI_CHECKOUT_SLOTS` override) — and self-cleaning: a RAII guard
//! removes the staging directory on every exit, and a sweep clears the
//! residue a killed process left behind. The burst that once exhausted
//! `/tmp` and killed every colliding lap with ENOSPC now finds at most
//! `slot_bound` staging workspaces in flight. A `just vendor import`
//! from a wrong fork state rewrites the tree cleanly and would silently
//! drop the fork module — this file is the pin that fails when that
//! happens.

use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;
use std::{env, fs, process, thread};

use attractor_steps::fork_checkout_slots::{
    self, DEFAULT_SLOTS, SLOTS_ENV, STAGING_PREFIX, Slots, StagingCleanup,
};

/// A scratch directory the test owns, isolated from the real temp dir's
/// live staging workspaces.
fn scratch(name: &str) -> PathBuf {
    let dir = env::temp_dir().join(format!("petri-fork-slots-{}-{}", process::id(), name));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("the scratch directory is created");
    dir
}

/// The slot bound is the documented default, and the environment
/// override only admits whole numbers of at least one — garbage and
/// zeros fall back to the default instead of deadlocking every
/// checkout.
#[test]
fn the_slot_bound_defaults_and_honors_the_environment() {
    use fork_checkout_slots::bound_from_override as bound;
    assert_eq!(
        bound(None),
        DEFAULT_SLOTS,
        "no override means the documented default"
    );
    assert_eq!(bound(Some("1")), 1);
    assert_eq!(bound(Some(" 4 ")), 4, "surrounding spaces trim");
    assert_eq!(
        bound(Some("0")),
        DEFAULT_SLOTS,
        "a zero bound would deadlock every checkout — the default stands"
    );
    assert_eq!(
        bound(Some("many")),
        DEFAULT_SLOTS,
        "unparsable bounds fall back to the default"
    );
    assert_eq!(
        SLOTS_ENV, "PETRI_CHECKOUT_SLOTS",
        "the override variable is exported as a stable, documented name"
    );
}

/// The semaphore the burst needs: with every slot held, an acquiring
/// pack WAITS — it does not unpack a staging workspace into the
/// exhausted temp dir — and takes its slot the moment one frees.
#[test]
fn a_full_slot_set_makes_the_next_pack_wait_then_proceed() {
    let slots = Slots::new(1);
    let held = slots.acquire();
    let (sent, got) = mpsc::channel();
    thread::scope(|scope| {
        let waiter = scope.spawn(|| {
            // The waiter parked on the one taken slot: nothing arrives
            // while it is held.
            let lease = slots.acquire();
            sent.send(()).expect("the waiter reports its slot");
            lease
        });
        assert!(
            got.recv_timeout(Duration::from_millis(300)).is_err(),
            "with the only slot held, the next pack waits instead of unpacking"
        );
        drop(held);
        got.recv_timeout(Duration::from_secs(5))
            .expect("the waiter takes the freed slot");
        waiter.join().expect("the waiter thread exits cleanly");
    });
}

/// The cleanup guarantee: a failed checkout's staging workspace is
/// removed — on error return, not only on success — so bursts cannot
/// inherit prior residue from this process.
#[test]
fn a_failed_pack_leaves_no_staging_workspace_behind() {
    let dir = scratch("cleanup");
    let staging = dir.join(format!("{STAGING_PREFIX}{}-0", process::id()));
    fs::create_dir_all(&staging).expect("the staging workspace is created");
    fs::write(staging.join("clone"), b"partial").expect("residue lands");

    let pack = || -> Result<(), String> {
        let _cleanup = StagingCleanup::new(staging.clone());
        Err("the clone failed mid-unpack".to_owned())
    };
    pack().expect_err("the fixture pack fails");

    assert!(
        !staging.exists(),
        "a failed pack's staging workspace is removed, not inherited by the next burst"
    );
}

/// The sweep removes only what it can prove stale: a dead owner's
/// workspace goes, a live owner's (this process's own) stays, and so
/// does anything that does not parse as a staging name.
#[test]
fn the_sweep_removes_only_dead_owners_workspaces() {
    let dir = scratch("sweep");
    let ours = dir.join(format!("{STAGING_PREFIX}{}-0", process::id()));
    fs::create_dir_all(&ours).expect("the own staging workspace is created");
    // A pid at the top of the u32 range cannot be live: the system's
    // pid allocation stays far below it.
    let dead = dir.join(format!("{STAGING_PREFIX}4294967295-0"));
    fs::create_dir_all(&dead).expect("the dead staging workspace is created");
    let unparsable = dir.join(format!("{STAGING_PREFIX}not-a-pid-0"));
    fs::create_dir_all(&unparsable).expect("the unparsable entry is created");
    let unrelated = dir.join("petri-other-thing");
    fs::create_dir_all(&unrelated).expect("the unrelated entry is created");

    let swept = fork_checkout_slots::sweep_stale(&dir);

    assert_eq!(
        swept,
        vec![dead.clone()],
        "only the dead owner's workspace is swept"
    );
    assert!(ours.exists(), "the live owner's workspace survives");
    assert!(
        unparsable.exists(),
        "an unparsable name survives (conservative)"
    );
    assert!(unrelated.exists(), "an unrelated entry survives");
}

/// The sweep is wired to the Linux liveness oracle; on other systems it
/// must remove nothing rather than risk a live workspace.
#[cfg(not(target_os = "linux"))]
#[test]
fn without_a_liveness_oracle_the_sweep_removes_nothing() {
    let dir = scratch("sweep-no-oracle");
    let foreign = dir.join(format!("{STAGING_PREFIX}4294967295-0"));
    fs::create_dir_all(&foreign).expect("the foreign staging workspace is created");
    assert!(
        fork_checkout_slots::sweep_stale(dir.as_path()).is_empty(),
        "no oracle, no removal — conservative by construction"
    );
}
