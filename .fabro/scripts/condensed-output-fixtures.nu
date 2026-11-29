#!/usr/bin/env nu
# prompt-lint: synthetic-seed-ids
# (the marker is for the canned gate output below: REAL crate names in
# the fixture lines — fabro-util, fabro-server — collide with the
# seed-id literal shape; they are cargo package names, never tracker ids)
# Condensed-output fixtures (denkhaus/work#1772): the pure core of the
# quality gate's --condensed mode over decisive canned shapes — the
# compile/progress noise predicate, the warning-block fold, the stream
# condenser, and the rustfmt diff-file extraction — plus the plumbing
# pins the mode rides on (the justfile arg passthrough and the gate's
# flag/tee surface). The develop graph's tester script line is pinned by
# the graph-contract smoke; the motivating class lives there too: the
# tester's stage output floods with cargo compile noise and the engine's
# output caps hide the REAL error on big builds.
#
#   nu .fabro/scripts/condensed-output-fixtures.nu

# `source` resolves relative to THIS file's directory (anchor_check.nu
# idiom); sourcing the gate brings the exported condensed helpers into
# scope (the seed-spec-paths battery pattern).
source ../../scripts/qualitygate.nu
const SCRIPT_DIR = (path self | path dirname)
let JUSTFILE = ($SCRIPT_DIR | path join '..' '..' 'justfile' | path expand)
let GATE_SCRIPT = ($SCRIPT_DIR | path join '..' '..' 'scripts' 'qualitygate.nu' | path expand)

def fail [what: string]: nothing -> nothing {
    print -e $"condensed-output-fixtures: FAIL — ($what)"
    exit 1
}

def expect-noise [line: string, expected: bool]: nothing -> nothing {
    let got = (compile-noise? $line)
    if $got != $expected {
        fail $"compile-noise? on '($line)' — expected ($expected), got ($got)"
    }
}

def expect-warning-header [line: string, expected: bool]: nothing -> nothing {
    let got = (warning-header? $line)
    if $got != $expected {
        fail $"warning-header? on '($line)' — expected ($expected), got ($got)"
    }
}

# The condensed view must equal the summary line (when anything was
# suppressed) followed by EXACTLY the kept lines, in order.
def expect-condensed [name: string, stream: list<string>, kept: list<string>, suppressed: int]: nothing -> nothing {
    let got = (condense-stream $stream)
    let wanted = (if $suppressed == 0 {
        $kept
    } else {
        ([$"[condensed: ($suppressed) compile/progress or warning line\(s\) suppressed]"] ++ $kept)
    })
    if $got != $wanted {
        print -e $"condensed-output-fixtures: condense-stream ($name) mismatch — expected:"
        print -e ($wanted | to json -r)
        print -e "got:"
        print -e ($got | to json -r)
        exit 1
    }
}

def expect-files [diff: string, expected: list<string>]: nothing -> nothing {
    let got = (fmt-diff-files $diff)
    if $got != $expected {
        print -e $"condensed-output-fixtures: fmt-diff-files mismatch — expected:"
        print -e ($expected | to json -r)
        print -e "got:"
        print -e ($got | to json -r)
        exit 1
    }
}

# ── compile-noise?: the cargo/nextest/bun progress classes ────────────
expect-noise '   Compiling fabro-util v0.1.0' true
expect-noise '    Checking fabro-server v0.1.0' true
expect-noise '   Downloaded proc-macro2 v1.0.0' true
expect-noise '  Downloaded 3 crates (12 MiB) in 1.2s' true
expect-noise '    Finished `dev` profile [unoptimized + debuginfo] target(s) in 1.23s' true
expect-noise '   Dropping 3 stale queue entries' true
expect-noise 'Starting 12 tests across 3 crates (run ID x)' true
expect-noise '        PASS [ 0.005s] fabro_util::redact::tests::masks' true
expect-noise '        SKIP [ 0.000s] fabro_util::tests::skipped' true
expect-noise '$ bun run typecheck' true
expect-noise 'Done in 1.23s' true
# the actionable classes are NOT noise — FAIL/Summary/errors/context stay
expect-noise 'error[E0308]: mismatched types' false
expect-noise 'error: could not compile `fabro-util` due to 1 previous error' false
expect-noise '  --> lib/foundation/fabro-util/src/lib.rs:12:5' false
expect-noise '        FAIL [ 0.100s] fabro_util::tests::failing' false
expect-noise 'Summary [ 12.3s] 12/12 tests run: 11 passed, 1 failed' false
expect-noise '' false

# ── warning-header?: the block-fold boundary ──────────────────────────
expect-warning-header 'warning: unused import: `foo::bar`' true
expect-warning-header 'warning: 3 warnings emitted' true
expect-warning-header 'error: unused variable: `x`' false
expect-warning-header '   = note: see the deny list' false

# ── condense-stream: the clippy-shaped failure ────────────────────────
# Two compile lines and a Finished line fold, the whole warning block
# (header + indented body + the emitted-count header) folds, and the
# error block rides intact with its context.
expect-condensed 'clippy failure' [
    '   Compiling libc v0.2.0'
    '    Checking fabro-util v0.1.0'
    'warning: unused import: `fabro_api::Client`'
    ' --> lib/foundation/fabro-util/src/lib.rs:3:5'
    '  |'
    '3 | use fabro_api::Client;'
    '  |     ^^^^^^^^^^^^^^^^^'
    '  |'
    '  = note: requested on the command line with -D warnings'
    'warning: 1 warning emitted'
    'error: unused import: `fabro_api::Client`'
    ' --> lib/foundation/fabro-util/src/lib.rs:3:5'
    '  |'
    '3 | use fabro_api::Client;'
    '  |     ^^^^^^^^^^^^^^^^^'
    '  |'
    '  = help: for further information visit the rustc book'
    'error: could not compile `fabro-util` due to 1 previous error'
    '    Finished dev profile in 4.2s'
] [
    'error: unused import: `fabro_api::Client`'
    ' --> lib/foundation/fabro-util/src/lib.rs:3:5'
    '  |'
    '3 | use fabro_api::Client;'
    '  |     ^^^^^^^^^^^^^^^^^'
    '  |'
    '  = help: for further information visit the rustc book'
    'error: could not compile `fabro-util` due to 1 previous error'
] 11

# No noise, nothing suppressed — the stream passes through UNCHANGED and
# carries no summary line (fail-open shape: unknown lines keep).
expect-condensed 'pure error stream' [
    'error[E0308]: mismatched types'
    '  --> src/lib.rs:10:5'
] [
    'error[E0308]: mismatched types'
    '  --> src/lib.rs:10:5'
] 0

# A blank line ends nothing inside a warning block — the fold consumes
# it and the next top-level line (the real error) survives.
expect-condensed 'blank-terminated warning block' [
    'warning: field x is never read'
    '  --> src/x.rs:1:1'
    ''
    'error: this is the real failure'
] [
    'error: this is the real failure'
] 3

# nextest: run-header and per-test progress fold; FAIL and Summary stay.
expect-condensed 'nextest failure' [
    'Starting 3 tests across 1 crate'
    '        PASS [ 0.001s] a::b'
    '        FAIL [ 0.002s] a::c'
    'Summary [ 0.003s] 3/3 tests run: 2 passed, 1 failed'
] [
    '        FAIL [ 0.002s] a::c'
    'Summary [ 0.003s] 3/3 tests run: 2 passed, 1 failed'
] 2

# ── fmt-diff-files: count + affected-file list instead of the diff ────
# Duplicate hunks in one file dedupe; first-seen order is kept; the
# trailing colon and line suffix strip (rustfmt names line only).
expect-files "Diff in lib/foundation/fabro-util/src/lib.rs:10:\n    -use foo;\nDiff in lib/foundation/fabro-util/src/lib.rs:44:\nDiff in lib/components/fabro-dot/src/tests.rs:1:\n" [
    'lib/foundation/fabro-util/src/lib.rs'
    'lib/components/fabro-dot/src/tests.rs'
]
expect-files '' []

# ── plumbing: the passthrough + flag surface ──────────────────────────
# The justfile recipe must collect extra args (bare `just qualitygate`
# still works, `just qualitygate --condensed` reaches the script) and
# forward them verbatim to the gate script.
let just = (open --raw $JUSTFILE)
if not ($just =~ '(?m)^qualitygate \*args:') {
    fail 'justfile lost the qualitygate arg passthrough — just qualitygate --condensed would die with an unexpected-argument error'
}
if not ($just =~ '(?m)^    nu scripts/qualitygate\.nu \{\{ args \}\}$') {
    fail 'justfile qualitygate recipe no longer forwards args verbatim to nu scripts/qualitygate.nu'
}
# The flag surface: main accepts --condensed and the full-transcript tee
# is wired (condensed output without the tee path hides the raw output
# with no way back).
let gate = (open --raw $GATE_SCRIPT)
if not ($gate =~ '(?m)^\s*--condensed\s') {
    fail 'qualitygate.nu lost the --condensed main flag — the tester stage would flood its stage output again (the engine caps stage output)'
}
if not ($gate | str contains 'GATE_CONDENSED_TEE') {
    fail 'qualitygate.nu lost the condensed full-transcript tee (GATE_CONDENSED_TEE) — condensed stage output must name the file holding the raw output'
}

print 'condensed-output-fixtures: OK — noise classes, warning fold, stream condenser, fmt file extraction, and the passthrough/flag/tee plumbing pins all hold'
# The exit pin (the seed-spec battery lesson): `source` auto-invokes the
# sourced script's `main` after this script's top level ends — without
# the explicit exit the gate's main would run here, re-enter
# battery-runner `all` through its loop-asset tier, and recurse
# (gate -> batteries -> this battery -> gate -> ...).
exit 0
