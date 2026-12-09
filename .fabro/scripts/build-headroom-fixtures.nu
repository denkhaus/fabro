#!/usr/bin/env nu
# Fixture battery for build-headroom-guard.sh (denkhaus/work#2045): the
# run sandbox root overlay saturated mid-build (rustc "No space left on
# device", SQLite disk-full), so the develop lane's env_guard stage now
# prunes the re-creatable build caches when the build filesystem is
# below a headroom threshold, and the toolchain image bakes
# CARGO_INCREMENTAL=0 (the incident's proven recovery posture) so the
# incremental cache never grows in the first place. This battery pins
# BOTH mechanisms from the tree:
#
#   (a) prune arm — forced low space against a scratch target dir and
#       cargo home: debug/incremental and registry/src are removed,
#       registry/cache is NEVER touched, the extensionless >10MiB test
#       binary in debug/deps is removed while the small extensionless
#       binary and every dotted artifact (.rlib/.d/.rmeta) survive,
#       exit 0 (advisory guard never reds a run);
#   (b) dry-run arm — forced low space with DRY_RUN: nothing is
#       deleted, every candidate is reported as "would prune";
#   (c) no-op arm — a real df reading with a 1 KiB threshold: the
#       guard reports "no prune needed" and deletes nothing (the
#       fail-open shape: a healthy disk never triggers a prune);
#   (d) wiring pins — the develop graph's env_guard script runs the
#       guard after the placement guard (POSIX sh, chained with &&), and
#       .fabro/Dockerfile.toolchain carries ENV CARGO_INCREMENTAL=0 (the
#       reserve side of the item's demand).
#
# Every arm points FABRO_HEADROOM_TARGET_DIR / FABRO_HEADROOM_CARGO_HOME
# at the scratch fixture — the real /opt/target of a run sandbox is
# never a battery target.
#
# Usage: nu .fabro/scripts/build-headroom-fixtures.nu   (exit 0 = all pass)

const SCRIPTS_DIR = (path self | path dirname)
const GUARD = ($SCRIPTS_DIR | path join 'build-headroom-guard.sh')

# Assert helper: record one case result, abort the battery on mismatch.
def expect [case: string, got, want] {
    if $got != $want {
        print $"build-headroom-fixtures: FAIL ($case)"
        print $"  got:  ($got | to json --raw)"
        print $"  want: ($want | to json --raw)"
        exit 1
    }
    print $"build-headroom-fixtures: pass ($case)"
}

# The scratch fixture tree: a target dir with an incremental cache, a
# deps dir carrying one large extensionless binary (>10 MiB, dd'd in
# explicit byte units so GNU and BSD dd agree), one small extensionless
# binary and one dotted artifact, plus a cargo home with registry/src
# (prunable) beside registry/cache (never pruned).
def make-fixture [root: string] {
    let target = ($root | path join 'target')
    let cargo = ($root | path join 'cargo-home')
    mkdir ($target | path join 'debug' 'incremental')
    mkdir ($target | path join 'debug' 'deps')
    mkdir ($cargo | path join 'registry' 'src')
    mkdir ($cargo | path join 'registry' 'cache')
    'x' | save --force ($target | path join 'debug' 'incremental' 'sess-abc')
    'x' | save --force ($target | path join 'debug' 'deps' 'small_bin')
    'x' | save --force ($target | path join 'debug' 'deps' 'lib-hash.rlib')
    'x' | save --force ($cargo | path join 'registry' 'src' 'some-crate')
    'x' | save --force ($cargo | path join 'registry' 'cache' 'some.crate')
    let big = ($target | path join 'debug' 'deps' 'big_test_bin')
    let dd = (do { ^dd if=/dev/zero of=($big | path expand) bs=1048576 count=11 } | complete)
    if $dd.exit_code != 0 {
        print $"build-headroom-fixtures: FAIL fixture dd could not create the 11MiB test binary"
        print ($dd.stderr | str trim)
        exit 1
    }
    {target: $target, cargo: $cargo}
}

# Run the guard against a fixture with the given overrides; returns the
# completed record (stdout/stderr/exit_code).
def run-guard [fixture: record, force_low: string, dry_run: string, min_kb: string] {
    with-env {
        FABRO_HEADROOM_TARGET_DIR: $fixture.target
        FABRO_HEADROOM_CARGO_HOME: $fixture.cargo
        FABRO_HEADROOM_FORCE_LOW: $force_low
        FABRO_HEADROOM_DRY_RUN: $dry_run
        FABRO_HEADROOM_MIN_KB: $min_kb
    } {
        do { ^sh $GUARD } | complete
    }
}

def exists [path: string] {
    ($path | path exists)
}

def main [] {
    let home_dir = (pwd)
    let scratch = (mktemp -d -t build-headroom.XXXX)
    try {
        # (a) prune arm: forced low, live prune.
        let a_fix = (make-fixture ($scratch | path join 'a'))
        let a = (run-guard $a_fix '1' '0' '8388608')
        expect 'a: guard exits 0 (advisory, never reds the run)' $a.exit_code 0
        expect 'a: debug/incremental pruned' (exists ($a_fix.target | path join 'debug' 'incremental')) false
        expect 'a: registry/src pruned' (exists ($a_fix.cargo | path join 'registry' 'src')) false
        expect 'a: registry/cache NEVER touched' (exists ($a_fix.cargo | path join 'registry' 'cache')) true
        expect 'a: large extensionless deps binary pruned' (exists ($a_fix.target | path join 'debug' 'deps' 'big_test_bin')) false
        expect 'a: small extensionless deps binary kept' (exists ($a_fix.target | path join 'debug' 'deps' 'small_bin')) true
        expect 'a: dotted deps artifact kept' (exists ($a_fix.target | path join 'debug' 'deps' 'lib-hash.rlib')) true
        expect 'a: prune is reported on stdout' ($a.stdout | str contains 'pruning re-creatable build caches') true

        # (b) dry-run arm: forced low, nothing deleted, would-prune reports.
        let b_fix = (make-fixture ($scratch | path join 'b'))
        let b = (run-guard $b_fix '1' '1' '8388608')
        expect 'b: guard exits 0' $b.exit_code 0
        expect 'b: incremental kept under dry-run' (exists ($b_fix.target | path join 'debug' 'incremental')) true
        expect 'b: registry/src kept under dry-run' (exists ($b_fix.cargo | path join 'registry' 'src')) true
        expect 'b: big binary kept under dry-run' (exists ($b_fix.target | path join 'debug' 'deps' 'big_test_bin')) true
        expect 'b: incremental named as would-prune' ($b.stdout | str contains 'would prune') true
        expect 'b: big binary named as would-prune' ($b.stdout | str contains 'big_test_bin') true
        expect 'b: no bytes freed by design' ($b.stdout | str contains 'no bytes freed by design') true

        # (c) no-op arm: real df reading, 1 KiB threshold (any healthy
        # disk is above it) — no prune, nothing deleted.
        let c_fix = (make-fixture ($scratch | path join 'c'))
        let c = (run-guard $c_fix '0' '0' '1')
        expect 'c: guard exits 0' $c.exit_code 0
        expect 'c: no prune needed reported' ($c.stdout | str contains 'no prune needed') true
        expect 'c: incremental kept' (exists ($c_fix.target | path join 'debug' 'incremental')) true
        expect 'c: registry/src kept' (exists ($c_fix.cargo | path join 'registry' 'src')) true
        expect 'c: big binary kept' (exists ($c_fix.target | path join 'debug' 'deps' 'big_test_bin')) true

        # (d) wiring pins: the guard runs in develop's env_guard (POSIX sh,
        # chained after the placement guard), and the toolchain image
        # bakes the incremental-off reserve.
        let graph = (open --raw ($SCRIPTS_DIR | path join '..' 'workflows' 'develop' 'workflow.fabro'))
        let guard_line = ($graph | lines | where {|l| ($l | str contains 'build-headroom-guard.sh')} | first)
        expect 'd: develop env_guard runs the headroom guard via sh' ($guard_line | str starts-with '        script="sh ') true
        expect 'd: headroom guard chains after the placement guard' ($guard_line | str contains 'toolchain-guard.sh develop && sh .fabro/scripts/build-headroom-guard.sh') true
        let dockerfile = (open --raw ($SCRIPTS_DIR | path join '..' 'Dockerfile.toolchain'))
        expect 'd: toolchain image bakes CARGO_INCREMENTAL=0 reserve' ($dockerfile | lines | any {|l| ($l | str trim) == 'ENV CARGO_INCREMENTAL=0'}) true
    } finally {
        cd $home_dir
        rm -rf $scratch
    }
}
