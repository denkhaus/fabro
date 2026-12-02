#!/usr/bin/env nu
# Warm a fresh worktree's cargo target directory from an already-built
# sibling (the shared build pool, operator decision 2026-12-01).
#
# Every worktree compiles the same dependency graph cold (9 to 22 GB and
# minutes per build agent today). A SHARED target directory is not an
# option: cargo locks it, and the worktrees invalidate each other's
# fingerprints. Hardlinks are: `cp -al` gives the new worktree its own
# directory tree whose files share inodes with the warm source, so the
# dependency artifacts exist twice in name and once on disk. Cargo never
# writes into an existing artifact file — it writes a new file and renames
# it over the old name, which leaves the shared inode untouched and gives
# the rebuilt artifact a new inode (pinned by the measurement in the PR).
#
# Only `target/debug` is linked: it carries the dependency set every
# build agent needs first. `target/debug/build` is dropped again after
# the link: build-script units carry fingerprints and dep-info files
# whose `rerun-if-changed` entries hold ABSOLUTE paths of the tree that
# built them, so a transplanted unit can read as fresh in a sibling tree
# and cargo silently reuses codegen from ANOTHER tree's spec (the
# coin-flip workspace build, work#1885). The pool shares ARTIFACTS,
# never build truth: build scripts recompile and rerun per tree. The
# source must be at rest — a target that was
# never built, or one a running build still holds (cargo's
# `target/debug/.cargo-build-lock` is taken), is skipped: linking a half-written
# directory would hand cargo truncated artifacts.
#
# Fail-open by design: this is an optimisation. A source without a warm
# target, or a destination that already has one, is a skip with a line on
# stderr, never a failure of the worktree creation.

# Link a source worktree's warm `target/debug` into a destination worktree.
export def main [
    --from: path # the worktree that holds the warm target (default: the primary worktree)
    --to: path # the worktree that receives the links (default: the current directory)
    --dry-run # print what would happen, link nothing
]: nothing -> nothing {
    let dest = (absolute ($to | default $env.PWD))
    let src = (absolute ($from | default (primary-worktree $dest) | default $dest))
    let src_debug = ($src | path join target debug)
    let dest_debug = ($dest | path join target)

    if $src == $dest {
        print -e $"warm-target-pool: no warm source other than ($dest) itself — cold start, nothing to link"
        return
    }
    if not ($src | path join target .rustc_info.json | path exists) {
        print -e $"warm-target-pool: no built target under ($src | path join target) — cold start, nothing to link"
        return
    }
    # A build in progress holds cargo's build lock; its target is half-written.
    for lock in [.cargo-build-lock .cargo-lock] {
        let probe = (do { ^flock -n ($src_debug | path join $lock) true } | complete)
        if $probe.exit_code != 0 {
            print -e $"warm-target-pool: a build holds ($src_debug | path join $lock) — cold start, nothing to link"
            return
        }
    }
    if ($dest_debug | path join debug | path exists) {
        print -e $"warm-target-pool: ($dest_debug | path join debug) already exists — keeping it"
        return
    }
    if not ($dest | path exists) {
        print -e $"warm-target-pool: destination ($dest) does not exist — nothing to link"
        return
    }

    let size = (dir-size $src_debug)
    if $dry_run {
        print $"warm-target-pool: dry-run — would hardlink ($size) from ($src_debug) into ($dest_debug)"
        return
    }

    let free_before = (free-bytes $dest)
    let started = (date now)
    mkdir $dest_debug
    let cp = (do { ^cp -al $src_debug $dest_debug } | complete)
    if $cp.exit_code != 0 {
        print -e $"warm-target-pool: cp -al failed \(exit ($cp.exit_code)\): ($cp.stderr | str trim | str substring 0..200)"
        print -e "warm-target-pool: the partially linked directory is removed; the worktree builds cold"
        let _ = rm --recursive --force ($dest_debug | path join debug)
        return
    }
    # The lock files came across as hardlinks: every pooled worktree would
    # hold the SAME lock inode as the source and as each other, and cargo
    # would serialise every build agent on it (observed 2026-12-01: two
    # worktrees' builds held the primary worktree's .cargo-build-lock).
    # Cargo recreates them; drop the links so each worktree locks alone.
    for lock in [.cargo-lock .cargo-build-lock .cargo-artifact-lock] {
        let path = ($dest_debug | path join debug $lock)
        if ($path | path exists) {
            let _ = rm --force $path
        }
    }
    # Build-script units must NOT travel: their fingerprints and dep-info
    # files carry absolute `rerun-if-changed` paths of the tree that built
    # them, so a transplanted unit can read as fresh in a sibling tree and
    # cargo silently reuses codegen generated from ANOTHER tree's spec —
    # the coin-flip `cargo build --workspace` at the tip (work#1885). The
    # pool shares ARTIFACTS, never build truth: dependencies stay warm,
    # build scripts recompile (cheap) and rerun in the new tree.
    let dest_build = ($dest_debug | path join debug build)
    if ($dest_build | path exists) {
        let _ = rm --recursive --force $dest_build
    }
    let free_after = (free-bytes $dest)
    let took = ((date now) - $started)
    print $"warm-target-pool: hardlinked ($size) from ($src_debug) into ($dest_debug) in ($took)"
    let used_mib = ((($free_before - $free_after) / 1048576) | math round)
    print $"warm-target-pool: disk used by the copy: ($used_mib) MiB \(the data is shared\)"
}

# The primary worktree of the repository `dir` belongs to (first path of
# `git worktree list`), or null when it cannot be resolved — the caller
# then cold-starts.
def primary-worktree [dir: string]: nothing -> any {
    let list = (do { git -C $dir worktree list --porcelain } | complete)
    if $list.exit_code != 0 {
        return null
    }
    let first = ($list.stdout | lines | where $it starts-with 'worktree ' | first)
    if $first == null {
        return null
    }
    # `worktree <path>`: strip the keyword and its space, keep the path's own leading slash.
    absolute ($first | str replace --regex '^worktree ' '')
}

# An absolute path as-is, a relative one resolved against the current
# directory (`path expand` alone would prefix a not-yet-existing absolute
# path with the cwd).
def absolute [p: string]: nothing -> string {
    if ($p | path type) == 'relative' { $p | path expand } else { $p }
}

# Human-readable apparent size of a directory (the bytes the names stand for, shared or not).
def dir-size [dir: string]: nothing -> string {
    let du = (do { ^du -sb $dir } | complete)
    let du = (do { ^du -sb $dir } | complete)
    let bytes = ($du.stdout | str trim | parse --regex '^(?<bytes>[0-9]+)\s' | first | get bytes | into int)
    if $bytes >= 1073741824 {
        let gib = (($bytes / 1073741824) | math round --precision 1)
        $"($gib) GiB"
    } else {
        let mib = (($bytes / 1048576) | math round)
        $"($mib) MiB"
    }
}

# Free bytes of the filesystem that holds `dir`.
def free-bytes [dir: string]: nothing -> int {
    ^df -B1 --output=avail $dir | lines | skip 1 | first | str trim | into int
}
