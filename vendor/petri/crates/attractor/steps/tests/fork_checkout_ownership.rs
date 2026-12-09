//! Fork presence pin (denkhaus/work#2032): checkout archives carry no
//! ownership, so the sandbox user that extracts a packed checkout owns
//! what it extracted — `/workspace/.git` included — and libgit2's
//! ownership check never reddens a quality gate over a packing-side
//! uid/gid mismatch. A `just vendor import` from a wrong fork state
//! rewrites the tree cleanly and would silently drop the fork module —
//! this file is the pin that fails when that happens.

use std::path::{Path, PathBuf};
use std::{fs, process};

use attractor_steps::fork_checkout_ownership;

/// Pack a small tree the way the checkout step does and prove every
/// entry — files, directories, and the `.git` directory the failure was
/// named after — carries uid 0 and gid 0 with no user/group name, so
/// extraction by ANY user lands that user's own ownership.
#[test]
fn packed_entries_carry_no_ownership() {
    let root = fixture("ownership");
    let mut files = 0;
    let mut builder = tar::Builder::new(Vec::new());
    builder.follow_symlinks(false);
    fork_checkout_ownership::append_dir(&mut builder, &root, Path::new(""), &mut files)
        .expect("the fixture tree packs");

    let bytes = builder.into_inner().expect("the archive finishes");
    let mut archive = tar::Archive::new(&bytes[..]);
    let mut seen = 0;
    for entry in archive.entries().expect("the archive parses") {
        let entry = entry.expect("every entry decodes");
        let header = entry.header();
        assert_eq!(
            header.uid().unwrap_or(u64::MAX),
            0,
            "entry {} carries a packing-side uid",
            entry.path().unwrap().display()
        );
        assert_eq!(
            header.gid().unwrap_or(u64::MAX),
            0,
            "entry {} carries a packing-side gid",
            entry.path().unwrap().display()
        );
        assert!(
            header
                .username()
                .unwrap_or_default()
                .map_or(true, str::is_empty),
            "entry {} carries a packing-side user name",
            entry.path().unwrap().display()
        );
        assert!(
            header
                .groupname()
                .unwrap_or_default()
                .map_or(true, str::is_empty),
            "entry {} carries a packing-side group name",
            entry.path().unwrap().display()
        );
        seen += 1;
    }
    assert!(
        seen >= 4,
        "expected the whole fixture tree, saw {seen} entries"
    );
    let expected_files = if cfg!(unix) { 5 } else { 3 };
    assert_eq!(
        files, expected_files,
        "the non-directory entries should have been counted"
    );
}

/// Mode bits survive the ownership strip — the delivery the GitHub
/// Actions checkout uses promises them, and only ownership is
/// normalized (denkhaus/work#2032).
#[test]
fn mode_bits_survive_the_ownership_strip() {
    let root = fixture("modes");
    let mut files = 0;
    let mut builder = tar::Builder::new(Vec::new());
    builder.follow_symlinks(false);
    fork_checkout_ownership::append_dir(&mut builder, &root, Path::new(""), &mut files)
        .expect("the fixture tree packs");
    let bytes = builder.into_inner().expect("the archive finishes");

    let mut archive = tar::Archive::new(&bytes[..]);
    let executable = archive
        .entries()
        .expect("the archive parses")
        .map(|entry| entry.expect("every entry decodes"))
        .find(|entry| entry.path().unwrap().ends_with("script.sh"))
        .expect("the executable entry is packed");
    assert_eq!(
        executable.header().mode().unwrap_or(0) & 0o777,
        0o755,
        "the executable's mode bits must survive the ownership strip"
    );
}

/// Build the fixture tree for one test: a workspace-shaped mini repo
/// with files, subdirectories, an executable, a symlink, and a `.git`
/// directory — the ownership failure the item names lived in `.git`.
fn fixture(name: &str) -> PathBuf {
    let root =
        std::env::temp_dir().join(format!("petri-fork-ownership-{}-{}", process::id(), name));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join(".git/refs/heads")).unwrap();
    fs::write(root.join(".git/HEAD"), b"ref: refs/heads/main\n").unwrap();
    fs::create_dir_all(root.join("lib")).unwrap();
    fs::write(root.join("lib/code.rs"), b"fn main() {}\n").unwrap();
    fs::write(root.join("README.md"), b"# fixture\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::write(root.join("script.sh"), b"#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(root.join("script.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink("lib/code.rs", root.join("latest.rs")).unwrap();
    }
    root
}
