//! Fork (denkhaus/work#2043): bound the parallel `/tmp` checkout staging
//! contention. Five queued laps released at once each unpacked a clone
//! into their own `petri-checkout-<pid>-<n>` staging workspace under the
//! temp dir CONCURRENTLY, and the burst exhausted the container's `/tmp`
//! — every colliding lap died instantly at `could not create …: No space
//! left on device`, while `/tmp` was clean minutes later (the contention
//! is transient, the kills are not).
//!
//! This module owns the bound and the cleanup on the pack side:
//!
//! - a process-wide slot semaphore ([`acquire`]) serializes the staging
//!   workspaces: at most [`slot_bound`] packs hold a staging directory at once,
//!   the rest wait. The default bound is `2` (one pack keeps another busy — the
//!   clone and the tar walk are I/O-heavy, so two in flight saturates the disk
//!   without exhausting it) and is overridden with the `PETRI_CHECKOUT_SLOTS`
//!   environment variable (values below `1` and unparsable values fall back to
//!   the default). The bound is captured when the first pack acquires.
//! - [`StagingCleanup`] removes a staging workspace on EVERY exit — success,
//!   error, and panic unwind — so a failed checkout leaves no residue for the
//!   next burst to inherit.
//! - [`sweep_stale`] removes staging workspaces whose owning process is gone (a
//!   killed server leaves its staging dirs behind; no Drop of its own runs). A
//!   sweep runs on every pack, under the slot, so the residue a SIGKILL'd
//!   process left cannot eat the next burst's budget. Liveness is probed
//!   through `/proc` (Linux — where the server container runs); elsewhere the
//!   sweep conservatively removes nothing.
//!
//! A `just vendor import` from a wrong fork state would silently drop
//! this module — the fork-only presence pin
//! (`tests/fork_checkout_slots.rs`) and the Fabro-side seam pin
//! (`lib/components/fabro-petri/tests/fork_checkout_slots.rs`) fail when
//! that happens.

use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, OnceLock};
use std::{env, fs, process};

/// The prefix every checkout staging workspace carries (the name is
/// `petri-checkout-<pid>-<n>`); the sweep keys on it.
pub const STAGING_PREFIX: &str = "petri-checkout-";

/// The environment variable that overrides the default slot bound.
pub const SLOTS_ENV: &str = "PETRI_CHECKOUT_SLOTS";

/// The default bound: two concurrent staging workspaces.
pub const DEFAULT_SLOTS: usize = 2;

/// The process-wide slot source: the semaphore every pack acquires.
static SLOTS: OnceLock<Slots> = OnceLock::new();

/// The effective slot bound: the `PETRI_CHECKOUT_SLOTS` value when it
/// parses to at least `1`, else the default `2`.
pub fn slot_bound() -> usize {
    bound_from_override(env::var(SLOTS_ENV).ok().as_deref())
}

/// The bound an override value admits: the parsed number when it is at
/// least `1`, else the default. Unparsable and zero values fall back to
/// the default rather than deadlocking every checkout.
pub fn bound_from_override(configured: Option<&str>) -> usize {
    configured
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|bound| *bound >= 1)
        .unwrap_or(DEFAULT_SLOTS)
}

/// The process-wide checkout slot: acquires a slot for one staging
/// workspace, blocking until one is free.
pub fn acquire() -> SlotLease<'static> {
    SLOTS.get_or_init(|| Slots::new(slot_bound())).acquire()
}

/// A slot semaphore: at most `bound` holders at once, the rest wait.
/// The process-wide instance is [`acquire`]; tests construct their own
/// so a bound they pick never leaks into the global state.
pub struct Slots {
    free:    Mutex<usize>,
    waiters: Condvar,
}

impl Slots {
    /// A semaphore admitting `bound` concurrent holders (`0` is clamped
    /// to `1` — a bound of zero would deadlock every checkout).
    pub fn new(bound: usize) -> Self {
        Self {
            free:    Mutex::new(bound.max(1)),
            waiters: Condvar::new(),
        }
    }

    /// Block until a slot is free and take it. The lease releases the
    /// slot on drop, waking one waiter.
    pub fn acquire(&self) -> SlotLease<'_> {
        let mut free = self
            .free
            .lock()
            .expect("the checkout slot mutex is poisoned");
        while *free == 0 {
            free = self
                .waiters
                .wait(free)
                .expect("the checkout slot mutex is poisoned");
        }
        *free -= 1;
        SlotLease { slots: self }
    }
}

/// One held checkout slot. Dropping it releases the slot and wakes the
/// next waiting pack.
pub struct SlotLease<'a> {
    slots: &'a Slots,
}

impl Drop for SlotLease<'_> {
    fn drop(&mut self) {
        let mut free = self
            .slots
            .free
            .lock()
            .expect("the checkout slot mutex is poisoned");
        *free += 1;
        self.slots.waiters.notify_one();
    }
}

/// Removes `dir` when dropped — on success, on error, and on a panic
/// unwind — so a failed checkout's staging workspace cannot linger and
/// eat the next burst's temp budget.
pub struct StagingCleanup(PathBuf);

impl StagingCleanup {
    /// Guard `dir` for removal at scope exit.
    pub fn new(dir: PathBuf) -> Self {
        Self(dir)
    }
}

impl Drop for StagingCleanup {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Remove the staging workspaces under `temp_dir` whose owning process
/// is gone, returning what was swept (the caller logs it). A workspace
/// whose pid is live — this process's own included — survives; so does
/// anything that does not parse as `petri-checkout-<pid>-…` (the sweep
/// is conservative: it only removes what it can prove stale).
pub fn sweep_stale(temp_dir: &Path) -> Vec<PathBuf> {
    let mut swept = Vec::new();
    let Ok(entries) = fs::read_dir(temp_dir) else {
        return swept;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(pid) = staging_pid(name) else {
            continue;
        };
        if pid == process::id() || !process_is_dead(pid) {
            continue;
        }
        let path = entry.path();
        if fs::remove_dir_all(&path).is_ok() {
            swept.push(path);
        }
    }
    swept
}

/// The pid segment of a `petri-checkout-<pid>-…` staging name, when it
/// parses.
fn staging_pid(name: &str) -> Option<u32> {
    name.strip_prefix(STAGING_PREFIX)?
        .split('-')
        .next()?
        .parse()
        .ok()
}

/// Whether `pid` names no live process. Linux probes `/proc` (the
/// server container runs there); elsewhere the answer is "alive" —
/// without a liveness oracle the sweep removes nothing rather than
/// risk another process's live workspace.
#[cfg(target_os = "linux")]
fn process_is_dead(pid: u32) -> bool {
    !Path::new("/proc").join(pid.to_string()).exists()
}

#[cfg(not(target_os = "linux"))]
fn process_is_dead(_pid: u32) -> bool {
    false
}
