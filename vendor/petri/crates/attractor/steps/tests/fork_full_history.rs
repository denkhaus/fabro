//! Fork presence pin (denkhaus/work#2063): the checkout always carries
//! the full history — the configured `[run.clone]` depth is not honored
//! at the clone, and a clone that comes out shallow anyway (the source
//! worktree was itself shallow) is refused loudly naming fabro-df60,
//! instead of silently truncating every publish bundle from the run at
//! the shallow boundary. A `just vendor import` from a wrong fork state
//! rewrites the tree cleanly and would silently drop the fork module —
//! this file is the pin that fails when that happens.

use std::path::{Path, PathBuf};
use std::process::{self, Command};
use std::{env, fs};

use attractor_steps::fork_full_history;

/// A repository with `commits` empty commits, committed under a stable
/// identity so every environment produces them.
fn repository(name: &str, commits: usize) -> PathBuf {
    let root = env::temp_dir().join(format!("petri-fork-history-{}-{}", process::id(), name));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("the fixture directory is created");
    git(&root, &["init", "--quiet"]);
    git(&root, &["config", "user.email", "pin@petri.test"]);
    git(&root, &["config", "user.name", "petri fork pin"]);
    for n in 1..=commits {
        git(&root, &[
            "commit",
            "--quiet",
            "--allow-empty",
            "-m",
            &format!("c{n}"),
        ]);
    }
    root
}

/// A shallow clone of `source` at depth 1 — the upstream arm that
/// delivers a shallow worktree (a cache recovery re-clone, a deepen
/// race) stands in for whatever produces one.
fn shallow_clone(source: &Path, name: &str) -> PathBuf {
    let root = env::temp_dir().join(format!("petri-fork-history-{}-{}", process::id(), name));
    let _ = fs::remove_dir_all(&root);
    let url = format!("file://{}", source.display());
    let dest = root.display().to_string();
    git(root.parent().expect("a temp path has a parent"), &[
        "clone",
        "--quiet",
        "--depth=1",
        url.as_str(),
        dest.as_str(),
    ]);
    root
}

fn git(dir: &Path, args: &[&str]) {
    let mut command = Command::new("git");
    command.args(args).current_dir(dir);
    let output = command.output().expect("git runs");
    assert!(
        output.status.success(),
        "git {:?} in {} failed: {}",
        args,
        dir.display(),
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A full clone of a full repository carries the whole history — every
/// commit, no shallow boundary — whatever the run's depth config said
/// (the clone never sees a `--depth` cut).
#[test]
fn a_full_source_clones_at_the_whole_history() {
    let source = repository("full-source", 3);
    let clone = env::temp_dir().join(format!("petri-fork-history-{}-clone", process::id()));
    let _ = fs::remove_dir_all(&clone);

    fork_full_history::clone_full_history(&source, &clone).expect("a full source clones");

    assert!(
        !clone.join(".git").join("shallow").is_file(),
        "a full-history clone carries no shallow boundary"
    );
    let output = Command::new("git")
        .args(["rev-list", "--count", "HEAD"])
        .current_dir(&clone)
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "3",
        "the clone carries every commit of the source"
    );
}

/// The shallow leak the fork closes: cloning a shallow worktree without
/// a depth cut still lands a shallow clone (the boundary is copied in),
/// so the fork module refuses it loudly — naming the class (fabro-df60)
/// and the fix — instead of delivering a silently truncated history.
#[test]
fn a_shallow_source_is_refused_loudly() {
    let source = repository("shallow-source", 3);
    let shallow = shallow_clone(&source, "shallow-source-clone");
    assert!(
        shallow.join(".git").join("shallow").is_file(),
        "the fixture is a shallow worktree, as upstream arms deliver"
    );
    let clone = env::temp_dir().join(format!("petri-fork-history-{}-refused", process::id()));
    let _ = fs::remove_dir_all(&clone);

    let error = fork_full_history::clone_full_history(&shallow, &clone)
        .expect_err("a shallow source must be refused");
    assert!(
        error.contains("fabro-df60"),
        "the refusal names the failure class: {error}"
    );
    assert!(
        error.contains("shallow"),
        "the refusal says what is wrong: {error}"
    );
    assert!(
        error.contains("unshallow"),
        "the refusal teaches the fix: {error}"
    );
}

/// The delivered record names the history that actually landed: the
/// full history, whatever depth the layers configured.
#[test]
fn the_delivered_depth_is_the_full_history_whatever_was_configured() {
    assert_eq!(fork_full_history::delivered_depth(0), 0);
    assert_eq!(fork_full_history::delivered_depth(100), 0);
    assert_eq!(fork_full_history::delivered_depth(7), 0);
}
