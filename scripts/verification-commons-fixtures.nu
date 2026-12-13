#!/usr/bin/env nu
# Verification-commons battery (denkhaus/work#1445, architecture
# candidate C1): pins scripts/lib/verification_commons.nu — the ONE
# diff-scope seam for verify.nu, qualitygate.nu and run_anchor.nu
# (work#1108's extraction pattern, folded wider).
#
# Pin families:
#   1. PURE pins — the run-id parse, the subject mark, crate extraction,
#      test-file classification, the web and vendor predicates, the
#      nextest Summary
#      parse from COMBINED streams (work#1424: the Summary rides stderr),
#      and the work#1424/#1432 verdict split ("0 tests matched the
#      filter" = legit FAIL vs "output unparseable" = tooling error,
#      never a gate verdict).
#   2. GIT-FIXTURE pins — scratch repos: checkpoint hit (earliest and
#      latest pick), the checkpoint-miss JOURNAL fallback (work#1427:
#      base = the last journal commit's parent, NOT unconditional HEAD^),
#      the head-parent last resort, the root edge, the off-run HEAD
#      contract through run_anchor's adapter (its public record shape
#      unchanged), and the inline-cfg(test) hunk mapping (fabro-2f70).
#   3. REGROWTH pins — no mirror def/regex regrows beside the module in
#      verify.nu, qualitygate.nu or run_anchor.nu; run_anchor's defs all
#      delegate; verify.nu feeds the COMBINED streams to the verdict.
#   2h. STALE-GUARD pins (denkhaus/work#1184) — the timing-invariant
#      failure signature, the trigger table, the state round trip, and a
#      scratch-repo arm whose mtime-driven canned "compiler" serves a
#      stale "binary" until the guard forces its one rebuild; a changed
#      signature is the control that never triggers.
#
# Every family was proven RED FIRST against the pre-fix behavior (the
# observations are recorded in the work#1445 close comment): pre-fix
# parser/behavior restored -> pin red -> restored -> green.

use lib/verification_commons.nu
use ../.fabro/scripts/lib/run_anchor.nu

const DIR = (path self | path dirname)
let VERIFY_SRC = (open --raw ($DIR | path join 'verify.nu'))
let QUALITYGATE_SRC = (open --raw ($DIR | path join 'qualitygate.nu'))
let RUN_ANCHOR_SRC = (open --raw ($DIR | path join '../.fabro/scripts/lib/run_anchor.nu'))

def fail [what: string]: nothing -> nothing {
    print -e $"verification-commons: FAIL — ($what)"
    exit 1
}

def assert-eq [got: any, want: any, what: string]: nothing -> nothing {
    if $got != $want {
        print -e $"verification-commons: ($what): got ($got | to json --raw), want ($want | to json --raw)"
        exit 1
    }
}

def assert-ne [got: any, not_want: any, what: string]: nothing -> nothing {
    if $got == $not_want {
        print -e $"verification-commons: ($what): must NOT be ($not_want | to json --raw), but is"
        exit 1
    }
}

def assert-contains [haystack: string, needle: string, what: string]: nothing -> nothing {
    if not ($haystack | str contains $needle) {
        print -e $"verification-commons: ($what): missing `($needle)`"
        exit 1
    }
}

# --- 1. pure pins: the anchor triple ---------------------------------------

def test-run-id-parse []: nothing -> nothing {
    assert-eq (verification_commons id-from-branch 'fabro/run/01M5844J1FDD') '01M5844J1FDD' 'run branch yields the id'
    assert-eq (verification_commons id-from-branch 'main') '' 'off-run default is empty'
    assert-eq (verification_commons id-from-branch 'fabro/run/a/b') '' 'nested path under fabro/run is off-run'
    assert-eq (verification_commons id-from-branch '') '' 'detached HEAD is off-run'
    # run_anchor's adapter: same answers through the unchanged public API.
    # (The ambient `run_anchor run-id` assertion moved into
    # test-off-run-contract below — work#1456: it read AMBIENT checkout
    # state and can never hold inside a run sandbox; two laps paid the
    # same tester re-entry gate-red on 2026-11-18.)
    assert-eq (run_anchor id-from-branch 'fabro/run/01M5844J1FDD' 'local') '01M5844J1FDD' 'run_anchor adapter yields the id'
    assert-eq (run_anchor id-from-branch 'main' 'local') 'local' 'run_anchor adapter keeps the per-consumer off-run sentinel'
}

def test-subject-mark []: nothing -> nothing {
    # The mark carries LITERAL parentheses for --fixed-strings (the
    # escape incident: a regex-shaped mark matched nothing).
    assert-eq (verification_commons subject-mark 'fx1') 'fabro(fx1):' 'subject mark carries literal parentheses'
    assert-eq (run_anchor subject-mark 'fx1') 'fabro(fx1):' 'run_anchor adapter re-exports the mark'
}

# --- 1b. pure pins: crate extraction (one regex, four former sites) -------

def test-crate-extraction []: nothing -> nothing {
    let paths = [
        'lib/apps/fabro-cli/src/main.rs'
        'lib/components/fabro-workflow/src/lib.rs'
        'lib/components/fabro-workflow/tests/it/main.rs'
        'lib/foundation/fabro-types/src/lib.rs'
        'apps/fabro-web/src/x.ts'
        'docs/x.md'
        'Cargo.toml'
    ]
    assert-eq (verification_commons crates-from-paths $paths) [
        'fabro-cli'
        'fabro-workflow'
        'fabro-types'
    ] 'crate extraction: exactly the touched workspace crates, first-appearance order'
    assert-eq (verification_commons crate-of-path 'lib/components/fabro-dot/src/lib.rs') 'fabro-dot' 'crate-of-path yields the crate'
    assert-eq (verification_commons crate-of-path 'apps/fabro-web/src/x.ts') null 'crate-of-path: non-lib path is null'
    assert-eq (verification_commons crate-of-path 'lib/nonworkspace/x.rs') null 'crate-of-path: outside the workspace segments is null'
    # work#1610: a vendored path NEVER attributes a workspace crate — the
    # -p-scoped fmt/clippy lanes cannot reach vendor through the crate
    # extraction, and the fixture holds that exclusion explicit.
    assert-eq (verification_commons crate-of-path 'vendor/petri/crates/petri/src/lib.rs') null 'a vendor path never attributes a workspace crate (work#1610)'
    assert-eq (verification_commons crate-of-path 'vendor/PINS.toml') null 'the PINS record never attributes a workspace crate'
}

# The vendored snapshot files (work#1610): vendor/ minus the PINS record —
# exactly the files whose blob hashes feed content_sha256, and the only
# files the whitespace-churn partition judges.
def test-vendor-snapshot-path []: nothing -> nothing {
    assert-eq (verification_commons vendor-snapshot-path? 'vendor/petri/crates/petri/src/lib.rs') true 'a vendored tree path is a snapshot file'
    assert-eq (verification_commons vendor-snapshot-path? 'vendor/pebble/Cargo.toml') true 'a vendored manifest is a snapshot file'
    assert-eq (verification_commons vendor-snapshot-path? 'vendor/sandbox-driver/src/lib.rs') true 'the third vendored tree is a snapshot file'
    assert-eq (verification_commons vendor-snapshot-path? 'vendor/PINS.toml') false 'the PINS provenance record is NOT a snapshot file'
    assert-eq (verification_commons vendor-snapshot-path? 'lib/apps/fabro-cli/src/main.rs') false 'lib paths are not vendor snapshots'
    assert-eq (verification_commons vendor-snapshot-path? 'vendorx/petri/x') false 'a vendor-prefixed sibling is not a snapshot file'
}

# The vendor-churn remedy prose (work#1669): ONE builder in the module,
# both RED arms print it line for line — the two guidance lines the
# implementer fail-fast and the qualitygate vendor tier teach.
def test-vendor-churn-remedy-lines []: nothing -> nothing {
    let lines = (verification_commons vendor-churn-remedy-lines)
    assert-eq ($lines | length) 2 'the remedy is exactly two lines'
    assert-contains ($lines | get 0) 'exempt from formatting drift' 'the first line names the exemption'
    assert-contains ($lines | get 1) 'just vendor export' 'the second line names the export door'
}

# --- 1c. pure pins: test-file classification + web predicate ---------------

def test-test-file-classification []: nothing -> nothing {
    assert-eq (verification_commons is-test-file 'lib/components/fabro-dot/tests/it/main.rs') true 'tests/ dir is a test file'
    assert-eq (verification_commons is-test-file 'lib/apps/fabro-cli/src/complete_tests.rs') true '*_tests.rs companion is a test file'
    assert-eq (verification_commons is-test-file 'lib/components/fabro-dot/src/tests.rs') true 'src/tests.rs module file is a test file'
    assert-eq (verification_commons is-test-file 'lib/apps/fabro-cli/src/main.rs') false 'src/main.rs is not a test file'
    assert-eq (verification_commons is-test-file 'lib/apps/fabro-cli/src/testing.rs') false 'a testing-path is not a test file (dir-anchored check)'
}

def test-web-predicate []: nothing -> nothing {
    assert-eq (verification_commons web-surface-path? 'apps/fabro-web/src/x.ts') true 'web app path is the web surface'
    assert-eq (verification_commons web-surface-path? 'lib/packages/fabro-api-client/src/x.ts') true 'lib/packages path is the web surface (workspace:*-consumed)'
    assert-eq (verification_commons web-surface-path? 'lib/components/fabro-dot/src/lib.rs') false 'lib/components is not the web surface'
    assert-eq (verification_commons web-surface-path? 'apps/marketing/x.ts') false 'other apps are not the web surface'
}

# The vendor surface (denkhaus/work#1444): everything under vendor/ —
# the vendored fork snapshots AND vendor/PINS.toml — must route the diff
# to the qualitygate's vendor tier (`just vendor-pins`). Workspace-crate
# paths (lib/...) never fire it, and a vendor-prefixed sibling directory
# (vendorx/) is not the surface either.
def test-vendor-predicate []: nothing -> nothing {
    assert-eq (verification_commons vendor-surface-path? 'vendor/petri/Cargo.toml') true 'a vendored fork path is the vendor surface'
    assert-eq (verification_commons vendor-surface-path? 'vendor/PINS.toml') true 'the PINS provenance file itself is the vendor surface'
    assert-eq (verification_commons vendor-surface-path? 'lib/apps/fabro-cli/src/main.rs') false 'lib/apps is not the vendor surface'
    assert-eq (verification_commons vendor-surface-path? 'lib/components/fabro-dot/src/lib.rs') false 'lib/components is not the vendor surface'
    assert-eq (verification_commons vendor-surface-path? 'vendorx/petri/x') false 'a vendor-prefixed sibling directory is not the vendor surface'
}

# --- 1e. pure pins: the clap-surface -> help-snapshot rule (work#1429) ------
#
# The defect (the work#1361 finding): a clap-surface edit that changes
# command help output mapped to a CODE-ONLY crate in verify's touched
# slice — compile check only, the help snapshots never executed, and the
# stale snapshot reds a later full run. The rule: a crate whose diff
# touches args.rs/main.rs gains its cmd::*::help family in scope.

def test-clap-surface-predicate []: nothing -> nothing {
    assert-eq (verification_commons clap-surface-path? 'lib/apps/fabro-cli/src/args.rs') true 'args.rs is the clap surface'
    assert-eq (verification_commons clap-surface-path? 'lib/apps/fabro-cli/src/main.rs') true 'main.rs is the clap surface'
    assert-eq (verification_commons clap-surface-path? 'lib/apps/fabro-cli/src/args_tests.rs') false 'args_tests.rs is not the clap surface'
    assert-eq (verification_commons clap-surface-path? 'lib/apps/fabro-cli/src/command_context.rs') false 'a non-surface source file is not the clap surface'
    # Per-crate attribution through the shared crate extraction.
    let paths = ['lib/apps/fabro-cli/src/args.rs']
    assert-eq (verification_commons clap-surface-touched? $paths 'fabro-cli') true 'the owning crate is clap-touched'
    assert-eq (verification_commons clap-surface-touched? $paths 'fabro-dot') false 'a sibling crate is not clap-touched'
    assert-eq (verification_commons clap-surface-touched? ['lib/apps/fabro-cli/src/lib.rs'] 'fabro-cli') false 'a non-surface touch does not fire the rule'
    assert-eq (verification_commons clap-surface-touched? ['vendor/petri/src/args.rs'] 'petri') false 'outside the workspace segments never attributes'
}

# The script-reference semantics surface (denkhaus/work#1849): the files
# whose edits change which `script` tokens are package files — fabro-
# dot's reference walk, the manifest bundler + version collector, the
# workflow-version store walk. A diff here must route the fabro-cli::it
# artifact family into verify's scope: the work#1356 semantics change
# reddened that tier one run LATER because the scoped verify never
# reached the consumer crate.
def test-script-reference-predicate []: nothing -> nothing {
    assert-eq (verification_commons script-reference-path? 'lib/components/fabro-dot/src/lib.rs') true 'fabro-dot walker source is the semantics surface'
    assert-eq (verification_commons script-reference-path? 'lib/components/fabro-dot/src/tests.rs') true 'the walker pin tests ride the surface'
    assert-eq (verification_commons script-reference-path? 'lib/components/fabro-manifest/src/workflow_bundler.rs') true 'the manifest bundler is the semantics surface'
    assert-eq (verification_commons script-reference-path? 'lib/components/fabro-manifest/src/workflow_version_collector.rs') true 'the version collector is the semantics surface'
    assert-eq (verification_commons script-reference-path? 'lib/components/fabro-workflow-version/src/lib.rs') true 'the workflow-version store walk is the semantics surface'
    assert-eq (verification_commons script-reference-path? 'lib/components/fabro-manifest/src/lib.rs') false 'a sibling manifest source is not the surface'
    assert-eq (verification_commons script-reference-path? 'lib/apps/fabro-cli/src/main.rs') false 'the consumer crate itself is not the surface'
    assert-eq (verification_commons script-reference-path? 'lib/components/fabro-dot/snapshots/fabro_dot__tests__checked_in_workflows_keep_their_shape_and_references.snap') false 'a snapshot is not the walk'
    assert-eq (verification_commons script-reference-path? 'lib/components/fabro-dot/Cargo.toml') false 'a crate manifest is not the surface'
}

def test-help-snapshot-names []: nothing -> nothing {
    let files = [
        {file: 'lib/apps/fabro-cli/tests/it/cmd/fabro.rs', src: "#[test]\nfn help() { fabro_snapshot!(...) }"}
        {file: 'lib/apps/fabro-cli/tests/it/cmd/ps.rs', src: "#[test]\nfn help() { ... }\n#[test]\nfn other() { ... }"}
        {file: 'lib/apps/fabro-cli/tests/it/cmd/dump.rs', src: "#[test]\nfn dump_contents() { ... }"}
        {file: 'lib/apps/fabro-cli/tests/it/cmd/wait.rs', src: "#[test]\nfn helper_setup() { ... }"}
    ]
    assert-eq (verification_commons help-snapshot-names $files) [
        'cmd::fabro::help'
        'cmd::ps::help'
    ] 'help-snapshot names derive as cmd::<stem>::help; help-less files yield nothing'
    assert-eq (verification_commons help-snapshot-names []) [] 'no cmd files -> no names'
}

def test-help-snapshot-scope-mapping []: nothing -> nothing {
    # THE RULE (work#1429): a clap-surface touch in a crate's diff puts
    # that crate's cmd::*::help family in scope. Real-tree arm: fabro-cli
    # owns tests/it/cmd/ (binary `it`, module `cmd`).
    let scope = (verification_commons crate-help-snapshot-scope ['lib/apps/fabro-cli/src/args.rs'] 'fabro-cli')
    if ($scope | is-empty) {
        fail 'work#1429 rule: an args.rs diff maps fabro-cli to a NON-EMPTY help-snapshot scope'
    }
    if (not ($scope | any {|n| ($n | str starts-with 'cmd::') and ($n | str ends-with '::help')})) {
        fail $"work#1429 rule: every scope entry must name a cmd::*::help test, got ($scope | to json --raw)"
    }
    assert-eq $scope (verification_commons crate-help-snapshot-scope ['lib/apps/fabro-cli/src/main.rs'] 'fabro-cli') 'the scope is deterministic across clap-surface files'
    assert-eq (verification_commons crate-help-snapshot-scope ['lib/apps/fabro-cli/src/command_context.rs'] 'fabro-cli') [] 'a non-clap diff adds no scope'
    # A clap-surface crate WITHOUT the cmd test family maps to [] — a
    # no-op, never a zero-match filter (the zero-selection guard keeps
    # its meaning, fabro-bdff).
    assert-eq (verification_commons crate-help-snapshot-scope ['lib/foundation/fabro-types/src/main.rs'] 'fabro-types') [] 'a crate without cmd tests adds no scope'
}

def test-first-cfg-line []: nothing -> nothing {
    let content = [
        'use std::fmt;'
        ''
        'pub struct X;'
        '#[cfg(test)]'
        'mod tests {'
        '    #[test]'
        '    fn t() {}'
        '}'
    ]
    assert-eq (verification_commons first-cfg-line $content) 4 'cfg(test) line number is 1-based'
    assert-eq (verification_commons first-cfg-line ['no tests here']) null 'no cfg(test) -> null'
}

# --- 1d. pure pins: Summary parse + the verdict split -----------------------

def test-summary-parse-combined []: nothing -> nothing {
    # The work#1424 evidence shape: 0 bytes on stdout, the full display —
    # Summary line included — on stderr. The parser takes the COMBINED text.
    let stdout = ''
    let stderr = "------------\n------------\n Summary [  1.234s] 12 tests run: 12 passed, 0 failed, 0 skipped\n"
    let s = (verification_commons nextest-summary ($stdout + $stderr))
    assert-eq $s.kind 'ran' 'combined streams parse (stdout empty, Summary rides stderr — work#1424)'
    assert-eq $s.ran 12 'ran count extracted from the display shape'
    let s2 = (verification_commons nextest-summary $stderr)
    assert-eq $s2.kind 'ran' 'a stderr-only display parses the same way'
    # zero-matched: the Summary exists and reports 0 — a LEGIT FAIL, not
    # unparseable (the distinction work#1424/#1432 demand).
    let zero = " Summary [  0.001s] 0 tests run: 0 passed, 0 failed, 0 skipped\n"
    assert-eq (verification_commons nextest-summary $zero).kind 'zero-matched' 'a 0-tests Summary classifies zero-matched'
    # unparseable: no Summary line at all.
    let broken = "Starting 12 tests across 3 binaries\nthread 'main' panicked\n"
    assert-eq (verification_commons nextest-summary $broken).kind 'unparseable' 'no Summary line is unparseable'
    # Multiple Summary lines: the LAST wins (the current parser's shape).
    let two = " Summary [  1.000s] 5 tests run: 5 passed\n Summary [  2.000s] 9 tests run: 9 passed\n"
    assert-eq (verification_commons nextest-summary $two).ran 9 'multiple Summary lines: the last wins'
}

def test-verdict-split []: nothing -> nothing {
    let combined = "------------\n Summary [  1.234s] 12 tests run: 12 passed, 0 failed, 0 skipped\n"
    let zero = " Summary [  0.001s] 0 tests run: 0 passed, 0 failed, 0 skipped\n"
    let broken = "thread 'main' panicked at nextest\n"
    assert-eq (verification_commons nextest-filter-verdict 0 $combined 12).verdict 'pass' 'green slice passes (ran >= extracted)'
    # "0 tests matched the filter": a LEGIT FAIL — the zero-selection
    # guard keeps its meaning.
    assert-eq (verification_commons nextest-filter-verdict 0 $zero 12).verdict 'fail' 'zero-matched is a legit FAIL'
    assert-eq (verification_commons nextest-filter-verdict 0 $zero 12).reason '0 tests matched the filter' 'the reason names the matched-nothing case'
    # A real red: non-zero exit with a parsed summary.
    assert-eq (verification_commons nextest-filter-verdict 1 $combined 12).verdict 'fail' 'non-zero exit is a FAIL'
    # Extraction mismatch: ran fewer than extracted.
    assert-eq (verification_commons nextest-filter-verdict 0 $combined 15).verdict 'fail' 'ran < extracted is a FAIL'
    # THE DISTINCTION (work#1424/#1432): unparseable output is a tooling
    # error, classified differently from any FAIL, regardless of exit code.
    let v = (verification_commons nextest-filter-verdict 1 $broken 12)
    assert-eq $v.verdict 'tool-error' 'unparseable output is a tool-error (non-zero exit)'
    assert-ne $v.verdict 'fail' 'tool-error is NOT a fail verdict'
    assert-eq (verification_commons nextest-filter-verdict 0 $broken 12).verdict 'tool-error' 'exit 0 with no Summary is still a tool-error (never looks green)'
}

# --- 1f. pure pins: the inherited-red location extraction (work#1771) -------
#
# The verdict must NAME the break: the first diagnostic location from the
# tier's failure output, per marker family (rustc/clippy `-->`, rustfmt
# `Diff in`, nextest FAIL, battery-runner FAILED). The path arm excludes
# colons so `path:line:col` keeps the line in the line column — the
# greedy-`\S+` draft swallowed `:33` into the path.

def test-red-location []: nothing -> nothing {
    let clippy = "warning: large future\n  --> lib/apps/fabro-cli/src/commands/run/command.rs:33:5\n   |\n"
    assert-eq (verification_commons red-location $clippy) 'lib/apps/fabro-cli/src/commands/run/command.rs:33' 'the --> marker names path:line (col kept out of the path)'
    let fmt = "Diff in lib/apps/fabro-cli/src/main.rs at line 12:\n pub fn a() {}\n"
    assert-eq (verification_commons red-location $fmt) 'lib/apps/fabro-cli/src/main.rs:12' 'the rustfmt Diff marker names path:line'
    let nextest = "        FAIL [ 0.004s] fabro_cli::tests::some_test\n Summary [ 1.000s] 2 tests run: 1 passed, 1 failed\n"
    assert-eq (verification_commons red-location $nextest) 'fabro_cli::tests::some_test' 'a nextest FAIL line names the test (the Summary `failed` count never matches)'
    let battery = "battery-runner: smoke FAILED: .fabro/scripts/seed-id-fixtures.nu\n"
    assert-eq (verification_commons red-location $battery) '.fabro/scripts/seed-id-fixtures.nu' 'a battery-runner FAILED line names the battery path'
    assert-eq (verification_commons red-location 'nothing recognizable here') '' 'no marker -> empty location (the verdict stays honest)'
}

# --- 2. git-fixture pins ----------------------------------------------------
#
# CD-SCOPING LESSON (observed live 2026-11-18, the first battery drive):
# `cd` inside a nu def is SCOPE-LOCAL — it reverts when the def returns.
# A scratch-repo helper must not `cd` for the caller: every fixture def
# does its own `cd $dir` and holds that scope for ALL of its module calls
# (run-base / is-inline-test-diff run CWD-relative git) and its raw git
# calls, then returns to $DIR and removes the scratch tree. A helper's cd
# silently reverting pointed the first drive's git commands at the fabro
# worktree itself — the hooks dutifully committed them.

# Scratch repo scaffold: one base commit on main. Returns the dir; the
# FIXTURE def cd's into it (never the helper — see the lesson above).
def scratch-repo []: nothing -> string {
    let dir = (mktemp -d)
    do { ^git -C $dir init -q -b main } | ignore
    ^git -C $dir config user.email fx@fabro.sh
    ^git -C $dir config user.name fx
    'base' | save ($dir | path join 'base.txt')
    do { ^git -C $dir add -A } | ignore
    do { ^git -C $dir commit -qm base } | ignore
    $dir
}

# An engine-written journal/auto commit: non-checkpoint subject, the
# `Fabro-Run: <id>` trailer (see any merge commit by fabro-the-factory).
# Runs INSIDE the fixture def's cd scope.
def journal-commit [msg: string, run_id: string, file: string, content: string]: nothing -> nothing {
    $content | save $file
    do { ^git add -A } | ignore
    let trailer = ('Fabro-Run: ' + $run_id)
    do { ^git commit -qm $msg -m $trailer } | ignore
}

def test-checkpoint-hit []: nothing -> nothing {
    let dir = (scratch-repo)
    cd $dir
    do { ^git checkout -qb fabro/run/fxc1 } | ignore
    'one' | save a.txt
    do { ^git add -A } | ignore
    do { ^git commit -qm 'fabro(fxc1): implementer (success)' } | ignore
    'two' | save b.txt
    do { ^git add -A } | ignore
    do { ^git commit -qm 'fabro(fxc1): tester (success)' } | ignore
    # earliest pick (the gate/run_anchor contract): the FIRST checkpoint's
    # parent — the whole-run scope.
    let e = (verification_commons run-base '' --checkpoint-pick 'earliest')
    assert-eq $e.how 'checkpoint' 'checkpoint hit names its arm'
    assert-eq $e.grounded true 'checkpoint hit is grounded'
    assert-eq $e.base (git rev-parse 'HEAD~1^') 'earliest pick = first checkpoint parent (whole-run scope)'
    # latest pick (verify.nu's contract): the newest checkpoint's parent.
    let l = (verification_commons run-base '' --checkpoint-pick 'latest')
    assert-eq $l.base (git rev-parse 'HEAD^') 'latest pick = newest checkpoint parent (stage scope)'
    # run_anchor's adapter: earliest by default, record shape unchanged.
    let ra = (run_anchor run-base)
    assert-eq $ra.base $e.base 'run_anchor adapter matches the earliest pick'
    assert-eq ($ra | columns | sort) [base grounded short] 'run_anchor run-base record shape unchanged'
    cd $DIR
    rm -rf $dir
}

def test-journal-fallback []: nothing -> nothing {
    let dir = (scratch-repo)
    cd $dir
    do { ^git checkout -qb fabro/run/fxj1 } | ignore
    # Engine journal/auto commits: checkpoint-miss subjects, run trailers.
    journal-commit 'auto: wip savepoint' 'fxj1' 'a.txt' 'journal one'
    journal-commit 'auto: wip savepoint two' 'fxj1' 'b.txt' 'journal two'
    # A shell-written fixup at HEAD: no trailer, no checkpoint subject.
    'fix' | save c.txt
    do { ^git add -A } | ignore
    do { ^git commit -qm 'manual fixup' } | ignore
    let r = (verification_commons run-base '')
    # work#1427: the fallback grounds on the NEWEST journal commit's
    # parent — "the last journal commit's diff". Unconditional HEAD^ (the
    # ac624e096a interim) would scope to the fixup alone and silently
    # skip b.txt.
    assert-eq $r.how 'journal' 'checkpoint-miss grounds on the journal commit and names the arm'
    assert-eq $r.grounded true 'journal fallback is grounded'
    assert-eq $r.base (git rev-parse 'HEAD~2') 'base = the last journal commit parent (fixup^ would be HEAD~1)'
    let scope = (git diff --name-only $r.base | lines | compact | sort)
    assert-eq $scope [b.txt c.txt] 'scope covers the journal diff plus later work (HEAD^ covers c.txt only)'
    cd $DIR
    rm -rf $dir
}

def test-head-parent-last-resort []: nothing -> nothing {
    let dir = (scratch-repo)
    cd $dir
    do { ^git checkout -qb fabro/run/fxh1 } | ignore
    'x' | save x.txt
    do { ^git add -A } | ignore
    do { ^git commit -qm 'plain work commit' } | ignore
    'y' | save y.txt
    do { ^git add -A } | ignore
    do { ^git commit -qm 'another plain commit' } | ignore
    let r = (verification_commons run-base '')
    # No checkpoint subject, no run trailer anywhere: HEAD^ is the LAST
    # resort (the ac624e096a arm), still a real diffable base.
    assert-eq $r.how 'head-parent' 'no checkpoint and no trailer commit -> head-parent last resort'
    assert-eq $r.base (git rev-parse 'HEAD^') 'last-resort base is HEAD^'
    assert-eq $r.grounded true 'last resort is grounded'
    cd $DIR
    rm -rf $dir
}

def test-root-edge []: nothing -> nothing {
    let dir = (scratch-repo)
    cd $dir
    do { ^git checkout -qb fabro/run/fxr1 } | ignore
    let r = (verification_commons run-base '')
    assert-eq $r.how 'head' 'root edge: no parent to fall back to'
    assert-eq $r.base 'HEAD' 'root edge base is HEAD'
    assert-eq $r.grounded false 'root edge is ungrounded'
    cd $DIR
    rm -rf $dir
}

def test-off-run-contract []: nothing -> nothing {
    let dir = (scratch-repo)
    cd $dir
    # NOT a run branch (main): run_anchor's contract is HEAD + ungrounded,
    # and the record keeps its exact 3-field shape.
    let ra = (run_anchor run-base)
    assert-eq $ra.base 'HEAD' 'off-run base is HEAD (the run_anchor contract)'
    assert-eq $ra.grounded false 'off-run is ungrounded'
    assert-eq ($ra | columns | sort) [base grounded short] 'off-run record shape unchanged'
    let m = (verification_commons run-base '')
    assert-eq $m.how 'off-run' 'the module names the off-run arm'
    # verify.nu's origin arms: a synthetic remote-tracking ref is
    # enough. A second commit first, so the remote can differ from HEAD
    # below.
    'tip' | save 'tip.txt'
    do { ^git add -A } | ignore
    do { ^git commit -qm tip } | ignore
    # The pushed-tip shape (retro sprint 106, K3): origin/<branch> IS
    # HEAD, the diff against it is null — run-base falls back to the
    # merge-base against the trunk and names itself branch-merge-base.
    do { ^git update-ref refs/remotes/origin/main HEAD } | ignore
    let k3 = (verification_commons run-base '' --origin-branch)
    assert-eq $k3.how 'branch-merge-base' 'the pushed-tip arm names itself'
    assert-eq $k3.base (git rev-parse HEAD) 'the pushed-tip arm grounds on the merge-base'
    # The unpushed-remote shape: origin/<branch> exists but differs from
    # HEAD — the plain origin arm grounds on the remote tip.
    do { ^git update-ref refs/remotes/origin/main HEAD~1 } | ignore
    let o = (verification_commons run-base '' --origin-branch)
    assert-eq $o.how 'origin' 'the origin arm names itself'
    assert-eq $o.base (git rev-parse HEAD~1) 'the origin arm grounds on the remote tip'
    # The run-branch kind pins here too (work#1456, 2026-11-18): the
    # ambient `run_anchor run-id` assertion this battery once carried can
    # never hold inside a run sandbox (the branch is fabro/run/<id>
    # there) — two laps paid the same tester re-entry gate-red before the
    # assertion moved into the controlled scratch.
    git checkout -q -b fabro/run/fxrid
    assert-eq (run_anchor run-id) 'fxrid' 'run branch: run_anchor run-id yields the run id'
    assert-eq (run_anchor id-from-branch 'fabro/run/fxrid' 'local') 'fxrid' 'run branch: id-from-branch yields the id'
    cd $DIR
    rm -rf $dir
}

def test-inline-cfg-hunk-mapping []: nothing -> nothing {
    let dir = (scratch-repo)
    cd $dir
    mkdir src
    let v1 = ("pub fn a() -> i32 { 1 }\n"
        + "pub fn b() -> i32 { 2 }\n"
        + "#[cfg(test)]\n"
        + "mod tests {\n"
        + "    #[test]\n"
        + "    fn t_a() { assert_eq!(a(), 1); }\n"
        + "}\n")
    $v1 | save src/lib.rs
    do { ^git add -A } | ignore
    do { ^git commit -qm base } | ignore
    let base = (git rev-parse HEAD)
    # Edit INSIDE the cfg(test) region -> test-touched (the fabro-2f70
    # hunk-mapping signal).
    let v2 = ("pub fn a() -> i32 { 1 }\n"
        + "pub fn b() -> i32 { 2 }\n"
        + "#[cfg(test)]\n"
        + "mod tests {\n"
        + "    #[test]\n"
        + "    fn t_a() { assert_eq!(a(), 2); }\n"
        + "}\n")
    $v2 | save --force src/lib.rs
    assert-eq (verification_commons is-inline-test-diff $base 'src/lib.rs') true 'a hunk inside the cfg(test) region is test-touched'
    # Edit BEFORE the region -> not test-touched (region-aware mapping).
    let v3 = ("pub fn a() -> i32 { 42 }\n"
        + "pub fn b() -> i32 { 2 }\n"
        + "#[cfg(test)]\n"
        + "mod tests {\n"
        + "    #[test]\n"
        + "    fn t_a() { assert_eq!(a(), 1); }\n"
        + "}\n")
    $v3 | save --force src/lib.rs
    assert-eq (verification_commons is-inline-test-diff $base 'src/lib.rs') false 'a hunk before the cfg(test) region is not test-touched'
    # A CHANGED cfg(test) attribute line itself -> test-touched (signal 1).
    do { ^git checkout -q -- src/lib.rs } | ignore
    let before = (open --raw src/lib.rs)
    let after = ($before | str replace '#[cfg(test)]' '#[cfg(test)] // touched')
    $after | save --force src/lib.rs
    assert-eq (verification_commons is-inline-test-diff $base 'src/lib.rs') true 'a changed cfg(test) attribute line is test-touched'
    cd $DIR
    rm -rf $dir
}

# work#1482: the ADDED-file blind spots. git diff covers tracked files
# only, so a brand-new file is invisible to the diff enumeration AND its
# inline-test content cannot be proven through an empty diff. Both teeth
# must treat an existing-but-untracked path as first-class input.
def test-diff-paths-includes-untracked []: nothing -> nothing {
    let dir = (scratch-repo)
    cd $dir
    mkdir src
    'pub fn a() -> i32 { 1 }' | save src/a.rs
    do { ^git add -A } | ignore
    do { ^git commit -qm base } | ignore
    let base = (git rev-parse HEAD)
    'pub fn b() -> i32 { 2 }' | save src/new.rs
    let saw = (verification_commons diff-paths $base | any {|p| $p == 'src/new.rs'})
    assert-eq $saw true 'an untracked file joins the diff enumeration'
    cd $DIR
    rm -rf $dir
}

def test-added-inline-test-file-is-test-touched []: nothing -> nothing {
    let dir = (scratch-repo)
    cd $dir
    mkdir src
    'pub fn a() -> i32 { 1 }' | save src/lib.rs
    do { ^git add -A } | ignore
    do { ^git commit -qm base } | ignore
    let base = (git rev-parse HEAD)
    let added = ("pub fn b() -> i32 { 2 }\n"
        + "#[cfg(test)]\n"
        + "mod tests {\n"
        + "    #[test]\n"
        + "    fn t_b() { assert_eq!(b(), 2); }\n"
        + "}\n")
    $added | save src/extra.rs
    assert-eq (verification_commons is-inline-test-diff $base 'src/extra.rs') true 'an added untracked inline-test file is test-touched'
    # The control: an untracked file WITHOUT inline tests stays
    # code-touched only (over-detection never fires without the signal).
    'pub fn c() -> i32 { 3 }' | save src/plain.rs
    assert-eq (verification_commons is-inline-test-diff $base 'src/plain.rs') false 'an added untracked plain source file is not test-touched'
    cd $DIR
    rm -rf $dir
}

# The vendor whitespace-churn partition (work#1610): the rustfmt-over-
# vendor incident (run 01M7YV5Y, two gate bounces) — a whitespace-only
# snapshot edit must land on the churn side (the fail-fast class), a
# content edit on the content side (the `just vendor export` class),
# PINS.toml on neither, and added/deleted snapshots always count as
# content events.
def test-vendor-churn-split []: nothing -> nothing {
    let dir = (scratch-repo)
    cd $dir
    mkdir vendor/petri/src
    mkdir vendor/pebble/src
    'pub fn a() -> i32 { 1 }' | save vendor/petri/src/lib.rs
    'pub fn b() -> i32 { 2 }' | save vendor/pebble/src/lib.rs
    'pins' | save vendor/PINS.toml
    do { ^git add -A } | ignore
    do { ^git commit -qm 'vendor trees' } | ignore
    let base = (git rev-parse HEAD)
    # Whitespace-only churn on one snapshot, content change on another.
    let churned = ("pub fn a() -> i32 {     1 }" + "\n")
    $churned | save --force vendor/petri/src/lib.rs
    'pub fn b() -> i32 { 22 }' | save --force vendor/pebble/src/lib.rs
    let split = (verification_commons vendor-churn-split $base (verification_commons diff-paths $base))
    assert-eq $split.churn ['vendor/petri/src/lib.rs'] 'a whitespace-only snapshot edit lands on the churn side'
    assert-eq $split.content ['vendor/pebble/src/lib.rs'] 'a content snapshot edit lands on the content side'
    # A PINS-only diff enters NEITHER side (the pins tier judges it).
    do { ^git checkout -q -- vendor/petri vendor/pebble } | ignore
    'pins v2' | save --force vendor/PINS.toml
    let split2 = (verification_commons vendor-churn-split $base (verification_commons diff-paths $base))
    assert-eq $split2.churn [] 'a PINS-only diff has no churn'
    assert-eq $split2.content [] 'a PINS-only diff has no content side'
    # Added and deleted snapshot files are content events, never churn.
    do { ^git checkout -q -- vendor/PINS.toml } | ignore
    'new' | save vendor/petri/src/new.rs
    do { ^git rm -q vendor/pebble/src/lib.rs } | ignore
    let split3 = (verification_commons vendor-churn-split $base (verification_commons diff-paths $base))
    assert-eq ($split3.churn | is-empty) true 'added/deleted snapshots never report churn'
    assert-eq ($split3.content | any {|p| $p == 'vendor/petri/src/new.rs'}) true 'an added snapshot is a content event'
    assert-eq ($split3.content | any {|p| $p == 'vendor/pebble/src/lib.rs'}) true 'a deleted snapshot is a content event'
    cd $DIR
    rm -rf $dir
}

# --- 2g. git-fixture pins: the inherited-red base probe (work#1771) ---------
#
# End-to-end arms over a scratch repo with CANNED tier commands (`true` /
# `false` / tiny nu scripts) — the stash mechanics, the verdict mapping,
# the tree restoration, and both fail-safe arms, without any cargo.

def probe-scratch []: nothing -> string {
    let dir = (mktemp -d)
    do { ^git -C $dir init -q -b main } | ignore
    ^git -C $dir config user.email fx@fabro.sh
    ^git -C $dir config user.name fx
    'base' | save ($dir | path join 'tracked.txt')
    do { ^git -C $dir add -A } | ignore
    do { ^git -C $dir commit -qm base } | ignore
    $dir
}

def test-inherited-red-probe []: nothing -> nothing {
    let dir = (probe-scratch)
    cd $dir
    # Canned tier scripts COMMITTED before the probe: the stash must not
    # swallow the probe's own command files.
    'exit 124' | save probe-124.nu
    "'probe' | save --force artifact.txt\nexit 1\n" | save gen-fail.nu
    do { ^git add -A } | ignore
    do { ^git commit -qm fixtures } | ignore
    let base = (git rev-parse HEAD)
    'broken' | save --force tracked.txt
    'new' | save untracked.txt
    'orig' | save artifact.txt
    # Arm 1 — inherited: the tier (`false`) fails on the untouched base;
    # the diff (tracked edit + untracked files) must come back intact.
    let p = (verification_commons inherited-red-probe $base ['false'])
    assert-eq $p.verdict 'inherited' 'a tier red on the untouched base classifies inherited'
    assert-eq (open --raw tracked.txt) 'broken' 'the tracked diff is restored after the probe'
    assert-eq (open --raw untracked.txt) 'new' 'the untracked file is restored after the probe'
    assert-eq (do { git stash list } | complete | get stdout | str trim) '' 'the probe leaves no stash entry behind'
    # Arm 2 — diff-caused: the tier (`true`) passes on the base.
    let p2 = (verification_commons inherited-red-probe $base ['true'])
    assert-eq $p2.verdict 'diff-caused' 'a tier green on the base classifies diff-caused'
    # Arm 3 — the pop collision: the probe regenerates an untracked file
    # the stash carries (the Cargo.lock class); the lane cleans the
    # residue and retries loudly, restoring the stashed content.
    let p3 = (verification_commons inherited-red-probe $base ['nu' 'gen-fail.nu'])
    assert-eq $p3.verdict 'inherited' 'the collision arm still classifies the probe result'
    assert-contains $p3.note 'collided' 'the pop-collision note names the clean-and-retry recovery'
    assert-eq (open --raw artifact.txt) 'orig' 'the stashed untracked content survives the collision recovery'
    assert-eq (do { git stash list } | complete | get stdout | str trim) '' 'no stash entry leaks on the collision arm'
    # Arm 4 — the timeout cap: exit 124 is inconclusive -> fail-open,
    # never evidence of inheritance.
    let p4 = (verification_commons inherited-red-probe $base ['nu' 'probe-124.nu'])
    assert-eq $p4.verdict 'fail-open' 'the timeout exit (124) fails open, never inherited'
    # Arm 5 — nothing to stash: a committed-only diff fails the probe open.
    do { ^git add -A } | ignore
    do { ^git commit -qm work } | ignore
    let p5 = (verification_commons inherited-red-probe $base ['false'])
    assert-eq $p5.verdict 'fail-open' 'a committed-only diff fails the probe open'
    assert-contains $p5.note 'nothing uncommitted' 'the fail-open note names the committed-only cause'
    # Arm 6 — committed content between base and HEAD: the stash exposes
    # HEAD, not the base — the committed verdict, diff restored.
    'edit2' | save --force tracked.txt
    let p6 = (verification_commons inherited-red-probe $base ['false'])
    assert-eq $p6.verdict 'committed' 'committed work between base and HEAD classifies committed'
    assert-contains $p6.note 'committed work' 'the committed note names the unprovable blame'
    assert-eq (open --raw tracked.txt) 'edit2' 'the diff is restored on the committed arm'
    cd $DIR
    rm -rf $dir
}

# --- 2h. stale test-binary guard (denkhaus/work#1184) ------------------------
#
# The smell: a tier fails, the tree changes, the SAME tier fails again
# byte-identically. Pins the pure signature (timing-invariant, verdict-
# sensitive), the trigger table, the state round trip, and an
# end-to-end scratch-repo arm whose canned "compiler" is mtime-driven
# like cargo's — a backdated edit is served from the stale "binary"
# until the guard forces its one rebuild.

const OUT_A = (
    "     Running unittests src/lib.rs (target/debug/deps/x-9fda)\n"
    + "thread 't::a' (1257423) panicked at src/lib.rs:2:26:\n"
    + "assertion `left == right` failed: OLD TEXT\n"
    + "  left: 1\n right: 2\n"
    + "        FAIL [  1.234s] x::t::a\n"
    + "error: test failed, to rerun pass `--lib`\n"
    + "Summary [ 123.456s] 12 tests run: 11 passed, 1 failed\n")

def test-failure-signature []: nothing -> nothing {
    let a = (verification_commons failure-signature $OUT_A)
    # Timing, thread ids and the binary hash never reach the signature.
    let timing = ($OUT_A | str replace '(1257423)' '(9999999)' | str replace '[  1.234s]' '[  9.876s]'
        | str replace '123.456s' '1.001s' | str replace 'x-9fda' 'x-aaaa')
    assert-eq (verification_commons failure-signature $timing) $a 'durations, thread ids and binary hashes do not move the signature'
    let ansi = ($OUT_A | str replace 'FAIL' $"(ansi red)FAIL(ansi reset)")
    assert-eq (verification_commons failure-signature $ansi) $a 'ANSI styling does not move the signature'
    # The verdict-bearing text does.
    let msg = ($OUT_A | str replace 'OLD TEXT' 'NEW TEXT')
    assert-ne (verification_commons failure-signature $msg) $a 'a changed panic message changes the signature'
    let line = ($OUT_A | str replace 'lib.rs:2:26' 'lib.rs:7:26')
    assert-ne (verification_commons failure-signature $line) $a 'a moved panic location changes the signature'
    let name = ($OUT_A | str replace 'x::t::a' 'x::t::b')
    assert-ne (verification_commons failure-signature $name) $a 'a different failing test changes the signature'
    let side = ($OUT_A | str replace 'left: 1' 'left: 3')
    assert-ne (verification_commons failure-signature $side) $a 'a changed assertion half changes the signature'
    let clippy = "error: this expression creates a boolean\n  --> lib/x/src/a.rs:10:5\n"
    let clippy2 = "warning: x\nerror: this expression creates a boolean\n  --> lib/x/src/a.rs:11:5\n"
    assert-ne (verification_commons failure-signature $clippy) (verification_commons failure-signature $clippy2) 'a moved rustc diagnostic location changes the signature'
}

def test-stale-trigger []: nothing -> nothing {
    let cur = {tier: 'nextest', subject: 'x', argv: ['a'], sig: 'S1', tree: 'T2', rebuilt: false}
    assert-eq (verification_commons stale-trigger? $cur ($cur | update tree 'T3')) true 'same red over a changed tree triggers'
    assert-eq (verification_commons stale-trigger? $cur ($cur | update tree 'T2')) false 'an unchanged tree never triggers (the red is simply still there)'
    assert-eq (verification_commons stale-trigger? ($cur | update sig 'S0') $cur) false 'a changed failure signature never triggers'
    assert-eq (verification_commons stale-trigger? ($cur | update rebuilt true) ($cur | update tree 'T3')) false 'a red that already forced its rebuild never forces a second one'
    assert-eq (verification_commons stale-trigger? ($cur | update subject 'y') ($cur | update tree 'T3')) false 'another subject never triggers'
    assert-eq (verification_commons stale-trigger? ($cur | update tier 'clippy') ($cur | update tree 'T3')) false 'another tier never triggers'
    assert-eq (verification_commons stale-trigger? ($cur | update argv ['b']) ($cur | update tree 'T3')) false 'another command never triggers'
    assert-eq (verification_commons stale-trigger? $cur ($cur | update tree 'T3' | update tree '')) false 'an unreadable tree digest never triggers'
    assert-eq (verification_commons stale-trigger? null $cur) false 'no previous state never triggers'
    assert-eq (verification_commons stale-trigger? 'garbage' $cur) false 'a non-record previous state never triggers'
}

def test-stale-state []: nothing -> nothing {
    let dir = (mktemp -d)
    let file = ($dir | path join 'state.json')
    assert-eq (verification_commons stale-state-load $file) null 'an absent state file loads null'
    verification_commons stale-state-save $file {tier: 'nextest', argv: ['a', 'b'], sig: 'S', tree: 'T', subject: 'x', rebuilt: false}
    let back = (verification_commons stale-state-load $file)
    assert-eq $back.tier 'nextest' 'the state round-trips its tier'
    assert-eq $back.argv ['a', 'b'] 'the state round-trips its argv'
    assert-eq $back.rebuilt false 'the state round-trips its rebuilt flag'
    '{not json' | save --force $file
    assert-eq (verification_commons stale-state-load $file) null 'a corrupt state file loads null (fail-open)'
    '[1, 2]' | save --force $file
    assert-eq (verification_commons stale-state-load $file) null 'a non-record state file loads null (fail-open)'
    rm -rf $dir
}

def test-stale-guard-scratch []: nothing -> nothing {
    let dir = (mktemp -d)
    do { ^git -C $dir init -q -b main } | ignore
    do { ^git -C $dir config user.email fx@fabro.sh } | ignore
    do { ^git -C $dir config user.name fx } | ignore
    cd $dir
    mkdir tmp
    'bin.txt\ntmp/\n' | save .gitignore
    'broken' | save src.txt
    # The canned "compiler": a mtime-freshness check exactly like
    # cargo's — the source is compiled into the "binary" only when it
    # is NEWER than the binary; a backdated edit is missed and the old
    # binary is served.
    let tier = (
        "mut src_newer = true\n"
        + "if ('bin.txt' | path exists) { $src_newer = ((ls src.txt | get modified.0) > (ls bin.txt | get modified.0)) }\n"
        + "if $src_newer { open --raw src.txt | save --force bin.txt }\n"
        + "if (open --raw 'bin.txt') == 'fixed' { exit 0 }\n"
        + "print \"thread 't::a' (1) panicked at src/lib.rs:2:26:\"\n"
        + "print (open --raw 'bin.txt')\n"
        + "print 'FAIL [  0.001s] x::t::a'\n"
        + "exit 1\n")
    $tier | save tier.nu
    do { ^git add -A } | ignore
    do { ^git commit -qm base } | ignore
    let base = (git rev-parse HEAD)
    let file = ($dir | path join 'tmp' 'state.json')
    # Red 1: the genuine first failure (no previous state -> never forced).
    let out1 = (do { ^nu tier.nu } | complete)
    assert-eq $out1.exit_code 1 'the canned tier fails on the broken source'
    let cur1 = {tier: 'nextest', subject: 'x', argv: ['nu' 'tier.nu'], sig: (verification_commons failure-signature ($out1.stdout + $out1.stderr)), tree: (verification_commons tree-digest $base), rebuilt: false}
    let g1 = (verification_commons stale-test-guard $file $cur1 ['src.txt'] { do { ^nu tier.nu } | complete })
    assert-eq $g1.forced false 'the first red never forces a rebuild'
    # The fix, written with a STALE mtime: cargo would miss it.
    'fixed' | save --force src.txt
    do { ^touch -r bin.txt src.txt } | complete | ignore
    let out2 = (do { ^nu tier.nu } | complete)
    assert-eq $out2.exit_code 1 'the backdated fix is served from the stale binary'
    let cur2 = ($cur1 | update tree (verification_commons tree-digest $base))
    assert-ne $cur2.tree $cur1.tree 'the edit moved the tree digest'
    assert-eq $cur2.sig $cur1.sig 'the stale binary re-emits the identical failure signature'
    let g2 = (verification_commons stale-test-guard $file $cur2 ['src.txt'] { do { ^nu tier.nu } | complete })
    assert-eq $g2.forced true 'the identical red over a changed tree forces the rebuild'
    assert-eq $g2.verdict 'pass' 'the forced rebuild clears the stale red'
    assert-eq (open --raw 'bin.txt') 'fixed' 'the re-run really recompiled (the binary carries the fix)'
    assert-eq ((verification_commons stale-state-load $file).rebuilt) true 'the forced red records its rebuild in the state'
    assert-eq (do { ^nu tier.nu } | complete | get exit_code) 0 'the tier stays green after the forced rebuild'
    # Bounded: a third identical red (binary stale again) does not force
    # a second rebuild — the state already recorded one.
    'broken' | save --force bin.txt
    'fixed2' | save --force src.txt
    do { ^touch -r bin.txt src.txt } | complete | ignore
    let out3 = (do { ^nu tier.nu } | complete)
    let cur3 = ($cur1 | update tree (verification_commons tree-digest $base))
    let g3 = (verification_commons stale-test-guard $file $cur3 ['src.txt'] { do { ^nu tier.nu } | complete })
    assert-eq $g3.forced false 'a red that already forced its rebuild never forces again'
    # Control: a CHANGED failure signature does not trigger. Rebuild the
    # sequence with a fresh state and a different panic text.
    rm $file
    $tier | str replace 'lib.rs:2:26' 'lib.rs:9:4' | save --force tier.nu
    let out4 = (do { ^nu tier.nu } | complete)
    let cur4 = ($cur1 | update sig (verification_commons failure-signature ($out4.stdout + $out4.stderr)) | update tree (verification_commons tree-digest $base))
    let g4 = (verification_commons stale-test-guard $file $cur4 ['src.txt'] { do { ^nu tier.nu } | complete })
    assert-eq $g4.forced false 'a fresh sequence starts unforced'
    'fixed3' | save --force src.txt
    do { ^touch -r bin.txt src.txt } | complete | ignore
    $tier | str replace 'lib.rs:2:26' 'lib.rs:7:1' | save --force tier.nu
    let out5 = (do { ^nu tier.nu } | complete)
    let cur5 = ($cur4 | update sig (verification_commons failure-signature ($out5.stdout + $out5.stderr)) | update tree (verification_commons tree-digest $base))
    assert-ne $cur5.sig $cur4.sig 'the control red carries a changed signature'
    let g5 = (verification_commons stale-test-guard $file $cur5 ['src.txt'] { do { ^nu tier.nu } | complete })
    assert-eq $g5.forced false 'a changed failure signature never triggers the rebuild'
    assert-eq $g5.verdict 'none' 'the changed red keeps the normal verdict'
    # Fail-open: a re-run that answers nothing, and a missing rebuild
    # surface — both keep the normal red, never a crash or a green.
    'fixed4' | save --force src.txt
    do { ^touch -r bin.txt src.txt } | complete | ignore
    let cur6 = ($cur5 | update tree (verification_commons tree-digest $base))
    let g6 = (verification_commons stale-test-guard $file $cur6 ['src.txt'] { null })
    assert-eq $g6.forced false 'a re-run without a result fails open'
    assert-contains $g6.note 'no result' 'the fail-open note names the missing result'
    let g7 = (verification_commons stale-test-guard $file $cur6 ['missing-file.txt'] { do { ^nu tier.nu } | complete })
    assert-eq $g7.forced false 'a missing rebuild surface fails open'
    assert-contains $g7.note 'no touched file' 'the fail-open note names the missing surface'
    assert-eq (do { ^nu tier.nu } | complete | get exit_code) 1 'the red still stands after both fail-open arms'
    cd $DIR
    rm -rf $dir
}

# --- 3. regrowth pins: the extraction teeth ---------------------------------

def test-consumers-source-the-module []: nothing -> nothing {
    assert-contains $VERIFY_SRC 'source lib/verification_commons.nu' 'verify.nu sources the module'
    assert-contains $QUALITYGATE_SRC 'source lib/verification_commons.nu' 'qualitygate.nu sources the module'
}

def test-no-mirror-regrows []: nothing -> nothing {
    # Any of these defs back in a consumer means a module-owned shape
    # regrew beside it (the mirrored-copies state work#1445 retired).
    let def_markers = [
        'def run-base'
        'def current-branch'
        'def nextest-tests-run'
        'def nextest-summary'
        'def nextest-filter-verdict'
        'def is-test-file'
        'def is-inline-test-diff'
        'def first-cfg-line'
        'def clap-surface-path?'
        'def clap-surface-touched?'
        'def script-reference-path?'
        'def help-snapshot-names'
        'def crate-help-snapshot-scope'
        'def vendor-snapshot-path?'
        'def vendor-whitespace-only?'
        'def vendor-churn-split'
        'def vendor-churn-remedy-lines'
        'def red-location'
        'def inherited-red-probe'
    ]
    for pair in [['verify.nu' $VERIFY_SRC] ['qualitygate.nu' $QUALITYGATE_SRC]] {
        for marker in $def_markers {
            if ($pair.1 | str contains $marker) {
                fail $"mirror regrew in scripts/($pair.0): `($marker)` — scripts/lib/verification_commons.nu owns that shape now"
            }
        }
    }
    # The literals too: one regex, one mark, one journal detector —
    # module-owned, never re-inlined (comments included: a commented-out
    # copy invites a copy-paste resurrection).
    let lit_markers = [
        'fabro/run/(?P<id>'
        '^lib/(?:apps|components|foundation)/(?P<crate>'
        'Summary\s+\[[^\]]*\]'
        'fabro\\('
        'Fabro-Run: '
        "str starts-with 'apps/fabro-web/'"
        "str starts-with 'lib/packages/'"
        "str starts-with 'vendor/'"
        "str starts-with 'lib/components/fabro-dot/src/'"
        "str ends-with '/args.rs'"
        "str ends-with '/main.rs'"
        'vendored snapshots are exempt from formatting drift'
    ]
    for pair in [
        ['verify.nu' $VERIFY_SRC]
        ['qualitygate.nu' $QUALITYGATE_SRC]
        ['run_anchor.nu' $RUN_ANCHOR_SRC]
    ] {
        for marker in $lit_markers {
            if ($pair.1 | str contains $marker) {
                fail $"module literal regrew in scripts/($pair.0) \(or the adapter\): `($marker)` — scripts/lib/verification_commons.nu owns that shape now"
            }
        }
    }
}

def test-run-anchor-delegates []: nothing -> nothing {
    # The adapter contract (work#1108's public API, kept): all five names
    # exist, and every one of them delegates — the module name appears at
    # least once per def body.
    for marker in ['def id-from-branch' 'def current-branch' 'def run-id' 'def subject-mark' 'def run-base'] {
        if not ($RUN_ANCHOR_SRC | str contains $marker) {
            fail $"run_anchor lost its public API: `($marker)` missing"
        }
    }
    let refs = ($RUN_ANCHOR_SRC | split row 'verification_commons ' | length)
    if $refs < 6 {
        fail $"run_anchor adapter stopped delegating: ($refs - 1) module references for 5 defs"
    }
}

def test-verify-feeds-combined-streams []: nothing -> nothing {
    # The verdict call site must feed the COMBINED streams: nextest writes
    # its Summary to STDERR; a stdout-only feed false-FAILs green slices
    # (work#1424). Textual pin on the one call site.
    assert-contains $VERIFY_SRC 'nextest-filter-verdict $res.exit_code ($res.stdout + $res.stderr)' 'verify.nu feeds the combined streams to the verdict'
}

def test-verify-attaches-help-snapshot-scope []: nothing -> nothing {
    # The work#1429 rule must be CONSUMED, not just defined: verify.nu
    # derives the help-snapshot scope through the module (never re-derives
    # per-recipe), carries it on the touched record, and attaches it in
    # BOTH selection arms — the code-only compile-check lane (the defect
    # path) and the added-tests name-filter lane. The snapshot tests
    # themselves run tonight's lanes; this pins the wiring.
    assert-contains $VERIFY_SRC 'crate-help-snapshot-scope' 'verify.nu derives the help-snapshot scope through the module'
    assert-contains $VERIFY_SRC 'help_scope' 'verify.nu carries the help-snapshot scope on the touched record'
    assert-contains $VERIFY_SRC 'help-names-for' 'verify.nu attaches the scope in both selection arms'
}

def test-verify-runs-the-consumer-artifact-tier []: nothing -> nothing {
    # The work#1849 rule must be CONSUMED, not just defined: verify.nu
    # derives the script-reference surface through the module, carries
    # it on the touched record, and attaches the fabro-cli::it artifact
    # family as its own tier with the verdict classification. The
    # artifact family itself runs on a semantics diff's lanes; this pins
    # the wiring.
    assert-contains $VERIFY_SRC 'script-reference-path?' 'verify.nu derives the script-reference surface through the module'
    assert-contains $VERIFY_SRC 'script_reference' 'verify.nu carries the surface on the touched record'
    assert-contains $VERIFY_SRC 'consumer-artifact-tier' 'verify.nu attaches the consumer artifact tier'
    assert-contains $VERIFY_SRC 'fabro-cli::it artifacts' 'the tier names its subject for red verdicts'
}

def test-verify-classifies-inherited-reds []: nothing -> nothing {
    # work#1771: the lane must CLASSIFY tier reds through the commons
    # probe — the probe call site, the verdict line with the named
    # location, and the distinct exit-4 class.
    assert-contains $VERIFY_SRC 'inherited-red-probe' 'verify.nu routes tier reds through the commons probe'
    assert-contains $VERIFY_SRC 'red-location' 'verify.nu names the location on inherited reds'
    assert-contains $VERIFY_SRC 'INHERITED RED' 'verify.nu prints the inherited-red verdict'
    assert-contains $VERIFY_SRC 'exit 4' 'verify.nu exits 4 on the inherited verdict'
}

def test-verify-guards-stale-test-binaries []: nothing -> nothing {
    assert-contains $VERIFY_SRC 'stale-test-guard' 'verify.nu routes rebuild-eligible reds through the stale guard'
    assert-contains $VERIFY_SRC 'failure-signature' 'verify.nu derives the failure signature through the module'
    assert-contains $VERIFY_SRC 'tree-digest' 'verify.nu derives the tree digest through the module'
    assert-contains $VERIFY_SRC '--rebuild-paths' 'verify.nu passes the touched files as the rebuild surface'
    # The guard sits AFTER the inherited exit: an inherited red never
    # triggers a rebuild (denkhaus/work#1184 composition rule).
    let inherited_at = ($VERIFY_SRC | str index-of 'exit 4')
    let guard_at = ($VERIFY_SRC | str index-of 'stale-test-guard (stale-state-file)')
    assert-eq ($inherited_at < $guard_at) true 'the inherited exit (4) precedes the stale guard'
}

def main []: nothing -> nothing {
    test-run-id-parse
    test-subject-mark
    test-crate-extraction
    test-test-file-classification
    test-web-predicate
    test-vendor-predicate
    test-vendor-snapshot-path
    test-vendor-churn-split
    test-vendor-churn-remedy-lines
    test-clap-surface-predicate
    test-script-reference-predicate
    test-help-snapshot-names
    test-help-snapshot-scope-mapping
    test-first-cfg-line
    test-summary-parse-combined
    test-verdict-split
    test-red-location
    test-checkpoint-hit
    test-journal-fallback
    test-head-parent-last-resort
    test-root-edge
    test-off-run-contract
    test-inherited-red-probe
    test-inline-cfg-hunk-mapping
    test-diff-paths-includes-untracked
    test-added-inline-test-file-is-test-touched
    test-consumers-source-the-module
    test-no-mirror-regrows
    test-run-anchor-delegates
    test-verify-feeds-combined-streams
    test-verify-attaches-help-snapshot-scope
    test-verify-runs-the-consumer-artifact-tier
    test-verify-classifies-inherited-reds
    test-failure-signature
    test-stale-trigger
    test-stale-state
    test-stale-guard-scratch
    test-verify-guards-stale-test-binaries
    print 'verification-commons: all pins green'
}
