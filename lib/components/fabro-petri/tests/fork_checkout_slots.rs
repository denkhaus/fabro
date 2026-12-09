//! Fork presence pin (denkhaus/work#2043): the vendored petri checkout
//! BOUNDS its parallel temp-dir staging workspaces — a process-wide slot
//! semaphore serializes the packs (documented default 2, the
//! `PETRI_CHECKOUT_SLOTS` override), a RAII guard removes each staging
//! directory on every exit, and a sweep clears the residue a killed
//! process left. A released burst once unpacked five clones into
//! `/tmp/petri-checkout-*` concurrently, exhausted the container's
//! temp dir, and killed every colliding lap at checkout with ENOSPC.
//! The bound lives in the vendored fork tree
//! (`crates/attractor/steps/src/fork_checkout_slots.rs`), and a
//! `just vendor import` from a wrong fork state would rewrite the tree
//! cleanly and silently drop it. These tests exist only on the Fabro
//! side of the vendor seam: they fail when that happens, and the fix is
//! restoring the fork feature, never relaxing the pin.

use std::path::PathBuf;

fn vendored(relative: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .join("vendor/petri")
        .join(relative);
    #[expect(
        clippy::disallowed_methods,
        reason = "a presence pin reads small vendored files once at test start; \
                  async I/O buys nothing here"
    )]
    let text = std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "vendored petri is missing {relative} ({error}) — \
             a vendor sync dropped the fork feature (denkhaus/work#2043)"
        )
    });
    text
}

/// The slot module survives the vendor seam with its semaphore, its
/// documented bound and override, its cleanup guard, and its stale
/// sweep intact.
#[test]
fn the_checkout_slot_module_survives_the_vendor_seam() {
    let module = vendored("crates/attractor/steps/src/fork_checkout_slots.rs");
    for marker in [
        "pub fn acquire()",
        "pub fn sweep_stale",
        "pub struct StagingCleanup",
        "PETRI_CHECKOUT_SLOTS",
        "denkhaus/work#2043",
    ] {
        assert!(
            module.contains(marker),
            "fork_checkout_slots.rs lost `{marker}` — the checkout bound decayed"
        );
    }
}

/// The checkout step stays wired to the fork module: the pack acquires
/// the slot, sweeps stale residue, and guards the staging directory's
/// removal on every exit.
#[test]
fn the_checkout_step_stays_wired_to_the_slot_module() {
    let checkout = vendored("crates/attractor/steps/src/checkout.rs");
    for marker in [
        "fork_checkout_slots::acquire()",
        "fork_checkout_slots::sweep_stale(&env::temp_dir())",
        "fork_checkout_slots::StagingCleanup::new(staging.clone())",
    ] {
        assert!(
            checkout.contains(marker),
            "checkout.rs lost `{marker}` — the pack step unwired itself from the bound"
        );
    }
}
