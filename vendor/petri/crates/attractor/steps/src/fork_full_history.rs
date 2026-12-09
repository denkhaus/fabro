//! Fork (denkhaus/work#2063): the checkout always carries the full
//! history, whatever `[run.clone]` depth the layers configured and
//! whatever depth state the source worktree itself is in.
//!
//! Checkpoint publishing bundles the workspace commit and traverses its
//! whole ancestry, so a depth cut silently truncates every publish
//! bundle from the run at the shallow boundary (fabro-df60, fabro-6558,
//! mx-9251c9). Fork 603e40e forced the depth at the frontend lowering
//! (`crates/fabro/frontend/src/workflow_toml.rs` writes `depth = 0`
//! whatever the layers ask), but that arm never sees a shallow SOURCE:
//! `git clone file://<shallow worktree>` without `--depth` still lands
//! a shallow clone — the source's boundary is copied in — so whatever
//! upstream arm delivers a shallow worktree (a cache recovery re-clone,
//! a deepen race) leaked straight through into the sandbox checkout and
//! truncated the run's bundles. This module owns the forcing at the
//! clone itself: the clone never carries a `--depth` cut, and a clone
//! that comes out shallow anyway (the source worktree was shallow) is
//! refused loudly instead of delivering a silently truncated history.
//!
//! `enabled` stays the layers' decision; only history completeness is
//! forced. A `just vendor import` from a wrong fork state would silently
//! drop this module — the fork-only presence pin
//! (`tests/fork_full_history.rs`) and the Fabro-side seam pin
//! (`lib/components/fabro-petri/tests/fork_full_history.rs`) fail when
//! that happens.

use std::path::Path;
use std::process::Command;

/// The depth a delivered checkout records: the full history (0), never
/// the configured cut. The clone this module drives is the history that
/// lands in the workspace, so the delivered record names it truthfully —
/// a log that still said `depth 100` while the clone is full would hide
/// the forcing the way the shallow leak hid itself.
pub fn delivered_depth(configured: i64) -> i64 {
    // The configured depth is recorded by the config's own parse and
    // forced here: the checkout's contract is the full history.
    let _ = configured;
    0
}

/// Clone `source` into `clone` at the FULL history — the configured
/// depth is not honored — and refuse a clone that comes out shallow
/// anyway. `file://` is kept so a depth WOULD apply (Git ignores depth
/// on a plain local path); none is passed, because the full history is
/// the only history checkpoint publishing can bundle. A shallow result
/// then means the source worktree itself was shallow: the run fails
/// loudly at checkout — naming the class and the fix — instead of
/// truncating every publish bundle from the run later.
pub fn clone_full_history(source: &Path, clone: &Path) -> Result<(), String> {
    let url = format!("file://{}", source.display());
    let mut command = Command::new("git");
    command
        .args(["clone", "--quiet", "--no-hardlinks"])
        .arg(&url)
        .arg(clone);
    run(&mut command, "git clone")?;
    if clone.join(".git").join("shallow").is_file() {
        return Err(format!(
            "the checkout is shallow: {} is itself a shallow worktree and its boundary was \
             copied into the clone — checkpoint publishing traverses the whole ancestry \
             (fabro-df60), so deepen the repository worktree (git fetch --unshallow) before \
             starting the run",
            source.display()
        ));
    }
    Ok(())
}

/// Run `command` and return its stdout, or its stderr as the failure —
/// the checkout's own error shape, kept here so the module survives an
/// upstream merge that rewrites `checkout.rs`'s private helpers.
fn run(command: &mut Command, what: &str) -> Result<String, String> {
    command
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_GLOBAL", "/dev/null");
    let output = command
        .output()
        .map_err(|e| format!("could not run {what}: {e}"))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(format!(
            "{what} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))
    }
}
