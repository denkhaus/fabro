//! Fork presence pin (denkhaus/work#2063): the vendored petri checkout
//! always carries the FULL history — the `[run.clone]` depth the layers
//! configured is not honored, and a clone that comes out shallow anyway
//! (the source worktree was itself shallow) is refused loudly naming
//! fabro-df60, instead of silently truncating every publish bundle from
//! the run at the shallow boundary. The forcing lives in the vendored
//! fork tree on both arms — the frontend lowering (fork 603e40e,
//! re-landed by the snapshot that carries it) and the clone itself —
//! and a `just vendor import` from a wrong fork state would rewrite the
//! tree cleanly and silently drop either arm. These tests exist only on
//! the Fabro side of the vendor seam: they fail when that happens, and
//! the fix is restoring the fork feature, never relaxing the pin.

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
             a vendor sync dropped the fork feature (denkhaus/work#2063)"
        )
    });
    text
}

/// The clone-side forcing module survives the vendor seam with its
/// forcing and its loud shallow refusal intact.
#[test]
fn the_full_history_clone_module_survives_the_vendor_seam() {
    let module = vendored("crates/attractor/steps/src/fork_full_history.rs");
    for marker in [
        "pub fn delivered_depth",
        "pub fn clone_full_history",
        "fabro-df60",
        "unshallow",
    ] {
        assert!(
            module.contains(marker),
            "fork_full_history.rs lost `{marker}` — the checkout-side forcing decayed"
        );
    }
}

/// The checkout step stays wired to the fork module: the delivered depth
/// is the fork's (never the configured cut) and the clone goes through
/// the fork's full-history clone.
#[test]
fn the_checkout_step_stays_wired_to_the_fork_module() {
    let checkout = vendored("crates/attractor/steps/src/checkout.rs");
    for marker in [
        "fork_full_history::delivered_depth(checkout.depth)",
        "fork_full_history::clone_full_history(toplevel, clone)",
    ] {
        assert!(
            checkout.contains(marker),
            "checkout.rs lost `{marker}` — the clone unwired itself from the forcing"
        );
    }
}

/// The frontend arm (fork 603e40e, the fabro-df60 option a closure the
/// item re-lands): the lowering forces the full history whatever the
/// layers' `[run.clone]` depth says.
#[test]
fn the_frontend_forcing_survives_the_vendor_seam() {
    let frontend = vendored("crates/fabro/frontend/src/workflow_toml.rs");
    assert!(
        frontend.contains("settings.run.clone.depth = 0;"),
        "workflow_toml.rs lost the depth forcing — a wrong-state vendor import \
         dropped fork 603e40e again (denkhaus/work#2063)"
    );
}
