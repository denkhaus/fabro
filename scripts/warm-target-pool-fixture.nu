#!/usr/bin/env nu
# Fossil-transplant fixture for scripts/warm-target-pool.nu (work#1885).
#
# Seeds a source worktree's target/debug with a build-script unit whose
# dep-info carries ABSOLUTE paths of a foreign tree — the shape the warm
# pool once transplanted into a fresh worktree, where cargo treated the
# stale unit as fresh and progenitor codegen silently lost operations
# (the coin-flip `cargo build --workspace` at the tip, work#1885).
#
# The fixture asserts the warmed destination carries NO
# target/debug/build at all: build-script units are cheap to recompile,
# and cross-tree build truth must never travel with the pool. It also
# asserts a dependency artifact DID travel, so a warm SKIP can never
# pass vacuously.
#
# Usage: nu scripts/warm-target-pool-fixture.nu
# Exit 0 = the pool refuses the transplant. Exit 1 = the fossil survived
# (or the warm never happened — also a fail).

# A dep-info file pointing into a foreign tree: the fossil's tell.
def foreign-dep-info [foreign: string]: nothing -> string {
    $"bin target/debug/build/fabro-api-0000/build-script-build

$foreign/lib/foundation/fabro-api/build.rs
$foreign/lib/foundation/fabro-api/Cargo.toml
"
}

def cleanup [base: string]: nothing -> nothing {
    rm --recursive --force $base
}

def main []: nothing -> nothing {
    let script = ($env.CURRENT_FILE | path dirname | path dirname | path join scripts warm-target-pool.nu)
    let base = (mktemp -d -t 'warm-pool-fixture-XXXXXXXX' | str trim)
    let foreign = ([$base 'foreign-tree'] | path join)
    let src = ([$base 'src-worktree'] | path join)
    let dest = ([$base 'dest-worktree'] | path join)

    mkdir $foreign
    mkdir ([$src 'target' 'debug' 'build' 'fabro-api-0000' 'out'] | path join)
    mkdir ([$src 'target' 'debug' 'deps'] | path join)
    mkdir $dest

    # The warm's at-rest checks: a rustc info file marks a built target;
    # the build lock must exist so the flock probe reads unlocked.
    touch ([$src 'target' '.rustc_info.json'] | path join)
    touch ([$src 'target' 'debug' '.cargo-build-lock'] | path join)
    touch ([$src 'target' 'debug' 'deps' 'libsomereg-aaaa.rlib'] | path join)
    touch ([$src 'target' 'debug' 'build' 'fabro-api-0000' 'build-script-build'] | path join)
    touch ([$src 'target' 'debug' 'build' 'fabro-api-0000' 'out' 'codegen.rs'] | path join)
    foreign-dep-info $foreign | save --force ([$src 'target' 'debug' 'build' 'fabro-api-0000' 'build-script-build.d'] | path join)

    let warm = (do { nu $script --from $src --to $dest } | complete)
    if $warm.exit_code != 0 {
        print -e $"fixture: the warm script exited ($warm.exit_code): ($warm.stderr | str trim)"
        cleanup $base
        exit 1
    }

    let dest_debug = ([$dest 'target' 'debug'] | path join)
    let traveled = ([ $dest_debug 'deps' 'libsomereg-aaaa.rlib'] | path join)
    if not ($traveled | path exists) {
        print -e "fixture: the warm never linked the dependency artifacts — the assertion would pass vacuously"
        print -e $"fixture: warm stderr: ($warm.stderr | str trim)"
        cleanup $base
        exit 1
    }

    let fossil = ([$dest_debug 'build'] | path join)
    if ($fossil | path exists) {
        print -e "fixture: FAIL — the fossil build-script unit survived the warm; cross-tree build truth traveled with the pool (work#1885)"
        cleanup $base
        exit 1
    }

    print "fixture: PASS — dependencies traveled, the build-script unit did not"
    cleanup $base
}
