#!/usr/bin/env nu
# Deterministic verification dispatcher (fabro-6e7f, user directive
# 2026-09-14): ONE entry point that decides WHICH checks to run from the
# calling agent's workflow STEP plus the current diff — replacing the
# prompt-encoded scope rules that drifted (fabro-0d56, 01M20T9S8).
#
# Stages:
#   implementer — crate-scoped fmt + clippy (default features, -D warnings)
#                 on every code-touched crate, plus one clippy run with
#                 --features test-support for a crate that declares the
#                 feature (work#2014); for test-file-touched crates
#                 the new tests BY NAME FILTER when the diff only ADDS test
#                 files, the FULL crate suite when existing tests are edited
#                 (or name extraction comes up empty — fail-safe); a compile
#                 check for code-touched-only crates. Never the gate, never
#                 the workspace suite (the deterministic tester owns both).
#                 Plus the help-snapshot rule (work#1429): when the diff
#                 touches a crate's clap surface (args.rs/main.rs), that
#                 crate's cmd::*::help family joins its nextest selection
#                 Plus the loop-asset lane (work#1701): a diff touching
#                 .fabro/workflows/** or .fabro/skills/** selects the
#                 fabro-dot suite (the shape pins) and the loop-asset
#                 battery tier (battery-runner all). .fabro/scripts/**
#                 keeps its own battery discipline. Plus the root-scripts
#                 battery arm (retro sprint 107, K1): root scripts/**
#                 selects the battery tier without the fabro-dot
#                 compile.
#                 — a clap edit that moves help output can no longer pass
#                 verify without executing the snapshots.
#                 Plus the consumer tier (work#1849): a diff on the
#                 script-reference semantics surface (fabro-dot's
#                 reference walk, the manifest bundler/collector, the
#                 workflow-version store walk) runs fabro-cli::it's
#                 artifact family — the downstream consumer crate no
#                 touched-crate lane reaches, the exact hole the
#                 work#1356 break slipped through one run late.
#                 Plus the fabro-web lane (work#1304): when the diff touches
#                 apps/fabro-web/** or lib/packages/** (the bun workspace
#                 members), the web surface runs format:check + typecheck +
#                 tests (work#1992 added the biome format check). Its
#                 cold-start arm (work#1336) installs web deps first when
#                 node_modules is absent — a fresh checkout's first `bun
#                 test` used to die on a missing module until a manual
#                 `bun install`.
# Exit 0 = all checks green. First red stops (qualitygate style:
# `do { ^cmd } | complete`).
#
# Exit codes (work#1771): 0 green; 1 normal red (diff-caused or
# unclassifiable); 2 usage; 3 nextest tool error; 4 INHERITED red — the
# tier fails on the untouched base too, so the implementer files/routes
# the break instead of diagnosing it as their own. The classification
# rides the commons probe: on red, the SAME argv re-runs ONCE against
# the stashed base, bounded — zero added cost on a green lane.
# Touched-crate + base detection come from the shared verification
# commons (denkhaus/work#1445): the run-id parse, run-base (checkpoint
# hit + the work#1427 journal fallback), crate extraction, test-file /
# inline-cfg(test) classification, web-surface predicate, vendor-surface
# predicate, clap-surface/help-snapshot scope (work#1429), and the
# nextest Summary parser all live ONCE in scripts/lib/verification_
# commons.nu — this script keeps stage dispatch + tier policy only.
# Stale test-binary guard (denkhaus/work#1184): cargo's freshness check
# is mtime-driven, so an edit it misses is served from the OLD test
# binary — the tier re-fails with the previous run's exact panic text.
# On a non-inherited red the nextest tiers record the failure signature
# in tmp/verify-stale-test-binaries.json; when the next invocation fails
# the SAME tier byte-identically over a CHANGED tree, the guard touches
# the crate's touched files (one forced rebuild), re-runs the tier ONCE,
# and reports which outcome stands: 'STALE BINARY CONFIRMED' + a PASS
# line when the red clears, the normal red (exit 1) when it survives.
# Bounded: one forced rebuild per identical-failure sequence; every
# unreadable state, touch or re-run problem fails open to the red.
# The stage comes from the engine-injected FABRO_STAGE env (fabro-6e7f /
# fork_stage_env.rs) since v2 (fabro-a9cc); an explicit argument remains
# as a manual override.
source lib/verification_commons.nu

const PINNED_TOOLCHAIN = "nightly-2026-04-14"

# fabro-web lane (work#1304 + work#1336): a diff touching apps/fabro-web/**
# or lib/packages/** gets the web surface's format:check (work#1992) +
# typecheck + tests, the Rust
# lanes' tier shape. The repo root is the bun workspace ROOT (root
# bun.lock, bunfig.toml pins the isolated linker, Bun >= 1.3) — the
# cold-start install runs there; app scripts resolve through
# `bun run --cwd apps/fabro-web`.
const WEB_DIR = "apps/fabro-web"
const WEB_INSTALL_TIMEOUT_SECS = 600

# Bounded cold-start install (work#1336): `timeout` bounds a hung install;
# when the binary is absent (minimal image) the install runs unbounded —
# a missing guard is better than a broken lane.
def web-install-bounded [] {
    if (which timeout | is-empty) {
        do { ^bun install --frozen-lockfile } | complete
    } else {
        do { ^timeout $WEB_INSTALL_TIMEOUT_SECS bun install --frozen-lockfile } | complete
    }
}

# fabro-f750: FAIL paths print a bounded TAIL of the captured output.
# Cargo emits the actual diagnostics AFTER the warning preamble, so a
# head-bound can push the error past the cut (run 01M4KZ2BCS4C: an E0004
# sat behind a 2k-char warning preamble on a FAIL clippy verdict).
def output-tail [text: string, bound: int] {
    let trimmed = ($text | str trim)
    let length = ($trimmed | str length)
    if $length <= $bound {
        $trimmed
    } else {
        $trimmed | str substring ($length - $bound)..
    }
}


# The tier-red classifier (work#1771): every tier FAIL path routes here
# after printing its captured tail — the SAME argv re-runs ONCE against
# the untouched base (commons probe: git stash push/pop, bounded), and
# the verdict decides the exit:
#   inherited   -> exit 4, the verdict names tier + location: a
#                  PRE-EXISTING break the diff inherits — file it / route
#                  it, do NOT diagnose it as your own.
#   committed   -> exit 1, the red survives the stash but committed work
#                  sits between base and HEAD, so the blame is unproven.
#   diff-caused / fail-open -> exit 1, the normal red.
# The stale test-binary guard (denkhaus/work#1184) sits AFTER the
# inherited verdict — an inherited red is by definition not a stale
# binary, so exit 4 never triggers a rebuild — and only on tiers that
# pass --rebuild-paths (the nextest tiers: test binaries are what goes
# stale). When the guard forces its one rebuild and the re-run PASSES,
# this def RETURNS 'stale-cleared' instead of exiting: the tier is
# green, the caller carries on. Every other path exits.
def red-verdict-exit [
    base: string
    tier: string
    subject: string
    cmd_argv: list<string>
    fail_output: string
    --rebuild-paths: list<string> = []
] {
    let probe = (inherited-red-probe $base $cmd_argv)
    let short = (rev-short $base)
    if $probe.verdict == 'inherited' {
        let loc = (red-location $fail_output)
        let at = (if $loc == '' { '' } else { $" at ($loc)" })
        print $"verify: INHERITED RED — ($tier) ($subject) fails on the untouched base \(($short)\)($at) — a PRE-EXISTING break this diff inherited: file it / route it upstream, do NOT diagnose it as your own"
        if $probe.note != '' {
            print $"verify: probe note: ($probe.note)"
        }
        $env.LAST_VERIFY_FAIL = $"inherited-($tier)"
        exit 4
    }
    if $probe.verdict == 'diff-caused' {
        print $"verify: ($tier) ($subject) passes on the untouched base \(($short)\) — the break is in this diff \(normal red\)"
    } else {
        print $"verify: ($tier) ($subject) — the red could not be pinned on this diff \(probe: ($probe.verdict)\) — normal red"
    }
    if $probe.note != '' {
        print $"verify: probe note: ($probe.note)"
    }
    if ($rebuild_paths | is-not-empty) {
        # The guard sees the probe-restored tree (same content as the
        # failed run — the stash pop gives it fresh mtimes, which is
        # harmless: the digest is content-only).
        let current = {
            tier: $tier,
            subject: $subject,
            argv: $cmd_argv,
            sig: (failure-signature $fail_output),
            tree: (tree-digest $base),
        }
        let guard = (stale-test-guard (stale-state-file) $current $rebuild_paths {||
            do { run-external ...$cmd_argv } | complete
        })
        if $guard.forced and ($guard.verdict == 'pass') {
            return 'stale-cleared'
        }
        if $guard.forced and ($guard.verdict == 'fail') {
            print (output-tail $guard.output 3000)
        }
    }
    $env.LAST_VERIFY_FAIL = $tier
    exit 1
}

# The rebuild surface of a test-touched crate (denkhaus/work#1184): the
# crate's touched source and test files — the stale-binary guard touches
# exactly these when a tier fails byte-identically after an edit.
def paths-of-crate [t: record, crate: string] {
    $t.paths | where {|p| (crate-of-path $p) == $crate } | uniq
}

# Test-file / inline-cfg(test) classification (is-test-file,
# first-cfg-line, is-inline-test-diff) lives in the shared verification
# commons module — sourced above (denkhaus/work#1445).

# Crates touched by the diff, split into {code: [...], tests: [...]}:
# `tests` = crates with at least one test-file change, `code` = every
# touched crate (tests included — fmt/clippy cover them too).
# `help_scope` (work#1429): per-crate help-snapshot test names for every
# crate whose diff touches the clap surface (args.rs/main.rs). The rule
# lives ONCE in the module (crate-help-snapshot-scope); this composition
# only carries the result — a crate without a help-snapshot family drops
# out (no-op, never a zero-match filter).
def touched [] {
    let run = (run-base '' --origin-branch --checkpoint-pick 'latest')
    let base = $run.base
    # work#1482: the module's enumeration joins untracked files — the
    # bare git diff missed brand-new files, and their crates never ran.
    let paths = (diff-paths $base)
    let crate_paths = ($paths | where {|p| $p | str starts-with 'lib/' })
    let crates = (crates-from-paths $crate_paths)
    let test_files = ($crate_paths
        | where {|p| (is-test-file $p) or (is-inline-test-diff $base $p) })
    let test_crates = (crates-from-paths $test_files)
    # The clap surface (work#1429): the owning crate's cmd::*::help
    # family joins its nextest selection.
    let help_scope = ($paths
        | where {|p| clap-surface-path? $p}
        | each {|p| crate-of-path $p}
        | uniq
        | each {|c| ({crate: $c, names: (crate-help-snapshot-scope $paths $c)}) }
        | where {|r| ($r.names | is-not-empty)})
    # The web surface (work#1304): the bun workspace members, via the
    # shared predicate. lib/packages counts — fabro-api-client is
    # workspace:*-consumed by the web app, so its diffs verify through
    # the web suite too.
    let web = ($paths | any {|p| web-surface-path? $p})
    # The vendor whitespace partition (work#1610): the diff's vendored
    # snapshot files split into formatting churn and content changes —
    # the implementer stage fails fast on a churn-only vendor diff (the
    # run-01M7YV5Y class) before any crate lane.
    let vendor = (vendor-churn-split $base $paths)
    # The loop-asset surface (work#1701): checked-in workflow assets the
    # crate lanes cannot see — see the commons predicate. The root
    # scripts/** battery arm (retro sprint 107, K1) rides beside it.
    let loop_asset = ($paths | any {|p| loop-asset-path? $p})
    let root_scripts = ($paths | any {|p| root-scripts-path? $p})
    # The script-reference semantics surface (work#1849): the consumer
    # tier below keys on it — the full path list, not crate_paths, since
    # the surface is a subset of lib/ the crate lanes cannot single out.
    let script_reference = ($paths | any {|p| script-reference-path? $p})
    # The API spec surface (denkhaus/work#1773): a diff touching the
    # OpenAPI spec selects the api-mock-sync lane — required-field
    # changes must sync every sibling crate's mock JSON builders.
    let api_spec = ($paths | any {|p| $p == 'docs/public/api-reference/fabro-api.yaml'})
    {base: $base, how: $run.how, paths: $crate_paths, code: $crates, tests: $test_crates, test_files: $test_files, help_scope: $help_scope, web: $web, loop_asset: $loop_asset, root_scripts: $root_scripts, script_reference: $script_reference, vendor: $vendor, api_spec: $api_spec}
}

# Test function names declared under a test attribute in a file's Rust
# source: the attribute line (#[test], #[tokio::test(...)], #[e2e_test...],
# ...) sets a pending flag; the immediately following `fn <name>` captures
# the name. Extraction-only heuristic — an empty result never narrows
# verification (the caller falls back to the full crate suite).
def test-names [content: string] {
    mut names = []
    mut pending = false
    for l in ($content | lines) {
        let t = ($l | str trim)
        if ($t | str starts-with '#[') {
            if ($t | str contains 'test') { $pending = true }
        } else if $pending {
            let m = ($t | parse --regex '^(?:pub\s+)?(?:const\s+)?(?:async\s+)?fn\s+(?P<name>[A-Za-z0-9_]+)')
            if ($m | is-not-empty) {
                $names = ($names | append $m.name.0)
                $pending = false
            } else if ($t | str starts-with 'fn') or ($t | str starts-with 'pub fn') {
                $pending = false
            }
        }
    }
    $names
}

# The nextest Summary parser lives in the shared verification commons
# (nextest-summary / nextest-filter-verdict, with the work#1424/#1432
# FAIL-vs-tool-error classification) — sourced above.

# Per-crate nextest scope (fabro-7f58): when EVERY test-touched file in the
# crate is purely added (absent from the base, present in the worktree),
# run only the extracted test names; any file that edits existing tests
# (present in base — modified or deleted) widens to the full crate suite.
# Fail-safe on both edges: no extractable names and unclassifiable files
# both widen to the full suite.
def test-mode-for [base: string, files: list<string>] {
    mut added = []
    for p in $files {
        let old = (do { git show $"($base):($p)" } | complete)
        if $old.exit_code == 0 {
            return {mode: 'full', reason: $"($p) edits existing tests"}
        }
        if (not ($p | path exists)) {
            return {mode: 'full', reason: $"($p) deleted"}
        }
        $added = ($added | append $p)
    }
    mut names = []
    for p in $added {
        $names = ($names | append (test-names (open --raw $p)))
    }
    let flat = ($names | flatten | uniq | compact)
    if ($flat | is-empty) { return {mode: 'full', reason: 'no test names extracted'} }
    {mode: 'names', names: $flat}
}

# This crate's entry from the work#1429 help-snapshot scope ([] when the
# crate has none — e.g. a clap-surface diff in a crate without a
# tests/it/cmd/ family). The flatten matters: `get` on a table is
# column-oriented, so a one-row lookup yields list<list<string>> — the
# nextest spread and the expected count need the flat name list.
def help-names-for [help_scope: table, crate: string] {
    $help_scope | where {|h| $h.crate == $crate} | get -o names | default [] | flatten
}

# The by-name nextest tier, shared by the added-tests slice (fabro-7f58)
# and the work#1429 help-snapshot slices: verdict-classified (work#1424/
# work#1432), FAIL exits 1, tool-error exits 3 — never a silent green.
# No inherited-red probe here (work#1771): the name filter selects the
# diff's OWN added tests — a base re-run is guaranteed zero-matched and
# cannot distinguish inherited from diff-caused. The tier's reds are
# in-diff by construction (or a tool error: exit 3 above).
def nextest-names-tier [crate: string, names: list<string>, label: string] {
    print $"== nextest -p ($crate) \(($label): ($names | str join ', '))=="
    let t0 = (date now)
    let res = (do { ^cargo nextest run -p $crate --no-fail-fast --retries 2 ...$names } | complete)
    let secs = (((date now) - $t0) / 1sec | math round)
    # Zero-selection guard (fabro-bdff), classified by the shared
    # verdict (work#1424/work#1432). The summary travels on STDERR —
    # the verdict parses the COMBINED streams. Two different reds:
    #   FAIL (exit 1)      — a real test verdict: non-zero exit, or
    #                      the filter matched fewer tests than
    #                      extracted ("0 tests matched the filter"
    #                      included);
    #   TOOL-ERROR (exit 3) — the display has no Summary line at
    #                      all: the tool broke; NOT a gate verdict.
    let verdict = (nextest-filter-verdict $res.exit_code ($res.stdout + $res.stderr) ($names | length))
    if $verdict.verdict == 'tool-error' {
        print (output-tail ($res.stdout + $res.stderr) 3000)
        print "verify: TOOL-ERROR nextest — output unparseable (no Summary line in stdout+stderr): tooling failure, not a gate verdict (work#1424/#1432)"
        $env.LAST_VERIFY_FAIL = "nextest-tool-error"
        exit 3
    }
    if $verdict.verdict == 'fail' {
        print (output-tail ($res.stdout + $res.stderr) 3000)
        print $"verify: FAIL nextest ($crate) \(name filter: ($verdict.reason)\)"
        $env.LAST_VERIFY_FAIL = "nextest"
        exit 1
    }
    print $"verify: PASS nextest ($crate) \(($secs)s\)"
}

# The TS lane itself (work#1304): cold-start install when node_modules is
# absent, then the format check (work#1992), typecheck and the package test
# script (`bun run test` = `bun test --parallel`). First red exits — the Rust
# lanes' FAIL shape
# (captured-output tail, tier label, exit 1), never a `return`. The red
# paths classify through the inherited-red probe (work#1771); the
# install arm does NOT — it reads node_modules/registry state, not the
# diff, so a base re-run would reproduce the same environment failure.
def stage-web [base: string] {
    if (not ($"($WEB_DIR)/node_modules" | path exists)) {
        print $"verify: no node_modules in ($WEB_DIR) — installing web deps \(bun install --frozen-lockfile, bounded at ($WEB_INSTALL_TIMEOUT_SECS)s\) ..."
        let t0 = (date now)
        let res = (web-install-bounded)
        let dur = ((date now) - $t0)
        if $res.exit_code != 0 {
            print (output-tail ($res.stdout + $res.stderr) 3000)
            print "verify: FAIL bun-install fabro-web"
            exit 1
        }
        print $"verify: PASS bun-install fabro-web \(install took ($dur)\)"
    }
    print $"== bun run format:check — ($WEB_DIR) =="
    let res = (do { ^bun run --cwd $WEB_DIR format:check } | complete)
    if $res.exit_code != 0 {
        print (output-tail ($res.stdout + $res.stderr) 3000)
        print "verify: FAIL format:check fabro-web"
        red-verdict-exit $base 'format:check' $WEB_DIR ["bun" "run" "--cwd" $WEB_DIR "format:check"] ($res.stdout + $res.stderr)
    }
    print $"verify: PASS format:check fabro-web"
    print $"== bun run typecheck — ($WEB_DIR) =="
    let res = (do { ^bun run --cwd $WEB_DIR typecheck } | complete)
    if $res.exit_code != 0 {
        print (output-tail ($res.stdout + $res.stderr) 3000)
        print "verify: FAIL typecheck fabro-web"
        red-verdict-exit $base 'typecheck' $WEB_DIR ["bun" "run" "--cwd" $WEB_DIR "typecheck"] ($res.stdout + $res.stderr)
    }
    print $"verify: PASS typecheck fabro-web"
    print $"== bun run test — ($WEB_DIR) =="
    let res = (do { ^bun run --cwd $WEB_DIR test } | complete)
    if $res.exit_code != 0 {
        print (output-tail ($res.stdout + $res.stderr) 3000)
        print "verify: FAIL test fabro-web"
        red-verdict-exit $base 'test' $WEB_DIR ["bun" "run" "--cwd" $WEB_DIR "test"] ($res.stdout + $res.stderr)
    }
    print $"verify: PASS test fabro-web"
}

# One crate's full-suite nextest tier — the shared shape of the
# full-suite lane and the loop-asset arm (work#1705): --no-fail-fast
# --retries 2 (a load-bound host — a sibling build, a bench — must not
# kill a sound tier; the qualitygate's discipline), a timed PASS line, a
# captured-output tail on FAIL. The added-tests names tier keeps
# nextest-names-tier (different verdict accounting). The inherited-red
# probe (work#1771) covers this tier: a full-suite red on the stashed
# base is a PRE-EXISTING test break.
def nextest-crate-tier [
    crate: string
    base: string
    label: string
    --fail-hint: string = ''
    --rebuild-paths: list<string> = []
] {
    print $"== nextest -p ($crate) — ($label) =="
    let t0 = (date now)
    let res = (do { ^cargo nextest run -p $crate --no-fail-fast --retries 2 } | complete)
    let secs = (((date now) - $t0) / 1sec | math round)
    if $res.exit_code != 0 {
        print (output-tail ($res.stdout + $res.stderr) 3000)
        print $"verify: FAIL nextest ($crate) ($fail_hint)"
        let cleared = (red-verdict-exit $base 'nextest' $crate ["cargo" "nextest" "run" "-p" $crate "--no-fail-fast" "--retries" "2"] ($res.stdout + $res.stderr) --rebuild-paths $rebuild_paths)
        if $cleared != 'stale-cleared' { exit 1 }
        print $"verify: PASS nextest ($crate) \(after the forced rebuild\)"
        return
    }
    print $"verify: PASS nextest ($crate) \(($secs)s\)"
}

# The IT tier (retro sprint 108 K1): the plain nextest tiers build the lib
# target only — the `tests/it` integration target (the OpenAPI conformance
# net, the scenario lifecycle family) requires `--features test-support`
# and sits OUT silently otherwise. The measured cost of that silent
# sit-out: the IT cancel pair stayed red on the base since the #1908 flip
# (work#1934) until the sprint-108 review ran the documented invocation.
def it-tier [
    base: string
    --rebuild-paths: list<string> = []
] {
    print '== nextest -p fabro-server --test it (test-support, ci profile) — the IT tier =='
    let t0 = (date now)
    let res = (do { ^cargo nextest run -p fabro-server --test it --features test-support --profile ci --no-fail-fast } | complete)
    let secs = (((date now) - $t0) / 1sec | math round)
    if $res.exit_code != 0 {
        print (output-tail ($res.stdout + $res.stderr) 3000)
        print 'verify: FAIL it fabro-server — an IT red here is REAL: the plain lib tiers never run this target'
        let cleared = (red-verdict-exit $base 'it' 'fabro-server' ["cargo" "nextest" "run" "-p" "fabro-server" "--test" "it" "--features" "test-support" "--profile" "ci" "--no-fail-fast"] ($res.stdout + $res.stderr) --rebuild-paths $rebuild_paths)
        if $cleared != 'stale-cleared' { exit 1 }
        print 'verify: PASS it fabro-server (after the forced rebuild)'
        return
    }
    print $"verify: PASS it fabro-server \(($secs)s\)"
}

# The fabro-cli consumer tier (denkhaus/work#1849): the artifact family
# of the `it` target, selected by the `artifact` name filter — exactly
# the family the work#1356 script-reference semantics break reddened
# ONE RUN LATER, in the next full qualitygate, because no touched-crate
# lane ever reached the downstream consumer crate. A diff on the
# script-reference semantics surface runs it HERE, in the scoped verify
# slice of the change itself. Verdict-classified like the name-filter
# tiers (work#1424/#1432): a filter that matches nothing is a REAL FAIL
# (the family must exist — the zero-selection guard with expected 1),
# unparseable output is a tool error (exit 3), and reds classify through
# the inherited-red probe + the stale guard like every nextest tier.
def consumer-artifact-tier [
    base: string
    --rebuild-paths: list<string> = []
] {
    print '== nextest -p fabro-cli --test it (artifact family) — the consumer tier (work#1849) =='
    let t0 = (date now)
    let res = (do { ^cargo nextest run -p fabro-cli --test it --no-fail-fast --retries 2 artifact } | complete)
    let secs = (((date now) - $t0) / 1sec | math round)
    let argv = ["cargo" "nextest" "run" "-p" "fabro-cli" "--test" "it" "--no-fail-fast" "--retries" "2" "artifact"]
    let verdict = (nextest-filter-verdict $res.exit_code ($res.stdout + $res.stderr) 1)
    if $verdict.verdict == 'tool-error' {
        print (output-tail ($res.stdout + $res.stderr) 3000)
        print "verify: TOOL-ERROR nextest — output unparseable (no Summary line in stdout+stderr): tooling failure, not a gate verdict (work#1424/#1432)"
        $env.LAST_VERIFY_FAIL = "nextest-tool-error"
        exit 3
    }
    if $verdict.verdict == 'fail' {
        print (output-tail ($res.stdout + $res.stderr) 3000)
        print $"verify: FAIL nextest fabro-cli \(artifact family: ($verdict.reason)\)"
        let cleared = (red-verdict-exit $base 'nextest' 'fabro-cli::it artifacts' $argv ($res.stdout + $res.stderr) --rebuild-paths $rebuild_paths)
        if $cleared != 'stale-cleared' { exit 1 }
        print 'verify: PASS nextest fabro-cli (artifact family, after the forced rebuild)'
        return
    }
    print $"verify: PASS nextest fabro-cli \(artifact family, ($verdict.ran) tests, ($secs)s\)"
}

def stage-implementer [] {
    let t = (touched)
    # Vendor whitespace fail-fast (work#1610): a whitespace-only vendor
    # diff is formatting churn the snapshots are exempt from by design.
    # BEFORE the nothing-to-verify early return — a vendor-only diff must
    # still red here, it never verifies silently. No inherited-red probe
    # (work#1771): a POLICY verdict — the diff itself is the violation; a
    # base re-run has nothing to classify.
    if (($t.vendor.churn | is-not-empty) and ($t.vendor.content | is-empty)) {
        print $"verify: FAIL vendor-whitespace — ($t.vendor.churn | length) vendored file\(s\) changed whitespace-only \(formatting churn\): ($t.vendor.churn | str join ', ')"
        for line in (vendor-churn-remedy-lines) { print $line }
        $env.LAST_VERIFY_FAIL = "vendor-whitespace"
        exit 1
    }
    # The API-spec lane (denkhaus/work#1773): a required-field change in
    # the OpenAPI spec must reach every sibling crate's mock JSON
    # builders — the server conformance suite sees fabro-server only,
    # and a missed fabro-cli mock failed the whole crate suite at the
    # gate (run 01M8KS3S6FZHBY8E49ME7AXED0). The lint diffs the spec's
    # required arrays, anchors on the changed schema's most distinctive
    # sibling property, and reds on every mock builder out of sync.
    # BEFORE the nothing-to-verify return: a spec-only diff still runs
    # this lane.
    # The safety-invariants lane (denkhaus/work#2056): the line's
    # delete/reap/claim invariants asserted over board-shape fixtures —
    # UNCONDITIONAL, before the nothing-to-verify return, because the
    # 2026-12-07 composition bugs (#2041/#2043/#2055) lived in fixture
    # shapes no per-unit lane ever built. Pure nu, no cargo; the
    # qualitygate's battery tier (battery-runner all, both main paths)
    # carries the same battery for the gate itself.
    print "== safety-invariants lane (board-shape property fixtures, work#2056) =="
    let res = (do { ^nu scripts/safety-invariants-fixtures.nu } | complete)
    if ($res.exit_code != 0) {
        print (output-tail ($res.stdout + $res.stderr) 3000)
        print "verify: FAIL safety-invariants"
        red-verdict-exit $t.base 'safety-invariants' 'board fixtures' ["nu" "scripts/safety-invariants-fixtures.nu"] ($res.stdout + $res.stderr)
    }
    print "verify: PASS safety-invariants"
    # The log-curation lane (denkhaus/work#2330): the rootprint shipper
    # ships INFO only for allow-listed targets, so a lifecycle INFO line
    # whose target is missing from compose/rootprint-vector.yaml never
    # leaves the host — the worklist-empty schedule skip idled for an
    # hour with no record. UNCONDITIONAL, before the nothing-to-verify
    # return: pure nu, no cargo, and the allow-list can drift under any
    # diff.
    print "== log-curation lane (curated-INFO allow-list, work#2330) =="
    let res = (do { ^nu scripts/lint-log-curation.nu } | complete)
    if ($res.exit_code != 0) {
        print (output-tail ($res.stdout + $res.stderr) 3000)
        print "verify: FAIL log-curation"
        # No inherited-red probe (work#1771): a POLICY verdict — the
        # allow-list itself is the violation, and the lint does not
        # exist on the base to classify against.
        $env.LAST_VERIFY_FAIL = "log-curation"
        exit 1
    }
    print "verify: PASS log-curation"
    if $t.api_spec {
        print "== api-mock-sync lane \(spec required-field diff, work#1773\) =="
        let res = (do { ^nu scripts/lint-api-mock-sync.nu --base $t.base } | complete)
        if ($res.exit_code != 0) {
            print (output-tail ($res.stdout + $res.stderr) 3000)
            print "verify: FAIL api-mock-sync"
            red-verdict-exit $t.base 'api-mock-sync' 'spec' ["nu" "scripts/lint-api-mock-sync.nu" "--base" $t.base] ($res.stdout + $res.stderr)
        }
        print "verify: PASS api-mock-sync"
    }
    if (($t.code | is-empty) and (not $t.web) and (not $t.loop_asset) and (not $t.root_scripts)) {
        print "verify: no lib/ crates, no web surface, and no loop-asset diff — nothing to verify (parse-level checks belong to the brief)"
        return
    }
    # Base observability (work#1427): say WHICH fallback arm grounded the
    # scope — a recovery pass must be visible in the surviving output.
    if $t.how == 'journal' {
        print "verify: checkpoint miss on the run branch — base is the last journal commit's parent (work#1427 fallback)"
    } else if $t.how == 'head-parent' {
        print "verify: checkpoint and journal detection both missed — last-resort HEAD^ base"
    }
    print $"verify: code-touched=($t.code | str join ', ') test-file-touched=($t.tests | str join ', ')"
    if ($t.help_scope | is-not-empty) {
        # work#1429 observability: WHICH crates gained the help-snapshot
        # scope and how many of their cmd::*::help tests ride the lane.
        print $"verify: clap-surface diff \(args.rs/main.rs, work#1429\) — help-snapshot tests in scope for: ($t.help_scope | get crate | str join ', ')"
    }
    if $t.web {
        print $"verify: web surface touched \(($WEB_DIR), lib/packages\)"
    }
    # A FAIL path must EXIT, never `return`: `return` leaves the def and
    # main ends green — a red tier reads as exit 0 for every caller (the
    # just recipe, the run gate). Observed live 2026-11-01: three
    # `verify: FAIL nextest fabro-cli` runs, exit 0 each.
    for c in $t.code {
        print $"== fmt -p ($c) =="
        let res = (do { ^cargo $'+($PINNED_TOOLCHAIN)' fmt -p $c --check } | complete)
        if $res.exit_code != 0 {
            print $res.stderr
            print $"verify: FAIL fmt ($c)"
            red-verdict-exit $t.base 'fmt' $c ["cargo" $"+($PINNED_TOOLCHAIN)" "fmt" "-p" $c "--check"] ($res.stdout + $res.stderr)
        }
        print $"verify: PASS fmt ($c)"
    }
    # Per-crate progress with elapsed time (work#1410): a tool-ceiling
    # timeout (600s) kills verify mid-phase, and the captured output tail
    # is all a rerun sees — one duration-bearing line per completed phase
    # per crate keeps the surviving crate list (and each slice's cost)
    # visible instead of discarding it with the dead process.
    for c in $t.code {
        let label = ("== clippy -p " + $c + " (default features, deny warnings) ==")
        print $label
        let t0 = (date now)
        let res = (do { ^cargo $'+($PINNED_TOOLCHAIN)' clippy -p $c --all-targets -- -D warnings } | complete)
        let secs = (((date now) - $t0) / 1sec | math round)
        if $res.exit_code != 0 {
            print (output-tail $res.stderr 2000)
            print $"verify: FAIL clippy ($c)"
            red-verdict-exit $t.base 'clippy' $c ["cargo" $"+($PINNED_TOOLCHAIN)" "clippy" "-p" $c "--all-targets" "--" "-D" "warnings"] ($res.stdout + $res.stderr)
        }
        print $"verify: PASS clippy ($c) \(($secs)s\)"
    }
    # work#2014: a crate that declares a test-support feature is linted
    # under that feature too, once. The feature builds the crate's
    # cfg(any(test, feature = "test-support")) code WITHOUT cfg(test), a
    # compile shape the default arm never sees: fixtures lifted out of a
    # test module passed the default arm and were red only here (PR #836,
    # 14 findings in fabro-server's test_support.rs). Manifest-driven, so
    # there is no crate list to keep in step.
    for c in $t.code {
        let manifests = (glob $"lib/*/($c)/Cargo.toml")
        if ($manifests | is-empty) { continue }
        if ((open ($manifests | first) | get -o features.test-support) == null) { continue }
        print $"== clippy -p ($c) --features test-support \(deny warnings\) =="
        let t0 = (date now)
        let argv = ["cargo" $"+($PINNED_TOOLCHAIN)" "clippy" "-p" $c "--all-targets" "--features" "test-support" "--" "-D" "warnings"]
        let res = (do { ^cargo $'+($PINNED_TOOLCHAIN)' clippy -p $c --all-targets --features test-support -- -D warnings } | complete)
        let secs = (((date now) - $t0) / 1sec | math round)
        if $res.exit_code != 0 {
            print (output-tail $res.stderr 2000)
            print $"verify: FAIL clippy ($c) \(test-support feature\)"
            red-verdict-exit $t.base 'clippy(test-support)' $c $argv ($res.stdout + $res.stderr)
        }
        print $"verify: PASS clippy ($c) \(test-support feature\) \(($secs)s)"
    }
    let code_only = ($t.code | where {|c| $c not-in $t.tests })
    for c in $code_only {
        print $"== compile check -p ($c) =="
        let res = (do { ^cargo check -p $c --quiet } | complete)
        if $res.exit_code != 0 {
            print (output-tail $res.stderr 2000)
            print $"verify: FAIL compile ($c)"
            red-verdict-exit $t.base 'compile' $c ["cargo" "check" "-p" $c "--quiet"] ($res.stdout + $res.stderr)
        }
        print $"verify: PASS compile ($c)"
        # work#1429: a code-only clap-surface diff used to end HERE — the
        # help snapshots never executed, and a stale help snapshot landed
        # silently (the work#1361 finding). The owning crate's
        # cmd::*::help family joins the lane instead.
        let help_names = (help-names-for $t.help_scope $c)
        if ($help_names | is-not-empty) {
            nextest-names-tier $c $help_names 'help-snapshot tests, clap-surface diff (work#1429)'
        }
    }
    for c in $t.tests {
        let files = ($t.test_files | where {|p| (crate-of-path $p) == $c })
        let tm = (test-mode-for $t.base $files)
        if $tm.mode == 'names' {
            nextest-names-tier $c $tm.names 'added tests by name filter'
            # work#1429: the clap surface moved in a crate whose diff also
            # ADDS test files — the help-snapshot family runs as its own
            # slice (separate filters, so the added-tests verdict keeps
            # its extracted-name accounting). A full-suite crate already
            # covers the family, so it gains nothing here.
            let help_names = (help-names-for $t.help_scope $c)
            if ($help_names | is-not-empty) {
                nextest-names-tier $c $help_names 'help-snapshot tests, clap-surface diff (work#1429)'
            }
        } else {
            nextest-crate-tier $c $t.base $"full crate suite: ($tm.reason)" --rebuild-paths (paths-of-crate $t $c)
        }
    }
    # The IT tier (retro sprint 108 K1): the plain tiers never build
    # tests/it — the integration target (the OpenAPI conformance net, the
    # scenario lifecycle family) sits out silently without this. The
    # cancel-pair red-on-base window (work#1934) is the measured cost.
    if ('fabro-server' in $t.code) or ('fabro-server' in $t.tests) {
        it-tier $t.base --rebuild-paths (paths-of-crate $t 'fabro-server')
    }
    # The consumer-crate regression net (denkhaus/work#1849): a
    # script-reference semantics diff must redden fabro-cli's artifact
    # family HERE, in its own scoped verify slice — the work#1356 break
    # landed green because no touched-crate lane ever reached the
    # downstream consumer, and surfaced one run later as an unrelated
    # gate-red. The tier's rebuild surface is the semantics files
    # themselves: touching them forces the consumer's test binary
    # rebuild.
    if $t.script_reference {
        print "verify: script-reference semantics surface touched (work#1849) — the fabro-cli::it artifact family joins the scope"
        consumer-artifact-tier $t.base --rebuild-paths ($t.paths | where {|p| script-reference-path? $p})
    }
    # The loop-asset lane (work#1701): a diff touching checked-in
    # workflow assets (.fabro/workflows/**, .fabro/skills/**) selects the
    # fabro-dot suite (the shape pins — PR #674's reconcile stage sat
    # red for four days because no crate lane ever ran them) plus the
    # loop-asset battery tier (the same battery-runner surface the
    # qualitygate's loop tier drives). A .fabro/scripts/** diff keeps
    # its own battery discipline and gains nothing here.
    if $t.loop_asset {
        nextest-crate-tier fabro-dot $t.base "loop-asset diff (work#1701): the shape pins" --fail-hint "— a workflow asset changed shape or references; run `cargo insta accept` only after verifying the real graph, and ship the .snap update in the SAME diff"
    }
    # The battery tier runs for the workflow assets AND for root
    # scripts/** (retro sprint 107, K1: the verification_commons fixture
    # battery rotted a day because its lib diff selected nothing).
    if $t.loop_asset or $t.root_scripts {
        if $t.root_scripts {
            print "verify: root-scripts diff — the battery tier covers scripts/lib + its fixtures (no fabro-dot compile)"
        }
        print "== loop-asset battery tier (battery-runner all) =="
        let t0 = (date now)
        let res = (do { ^nu .fabro/scripts/battery-runner.nu all } | complete)
        let secs = (((date now) - $t0) / 1sec | math round)
        if $res.exit_code != 0 {
            print (output-tail ($res.stdout + $res.stderr) 3000)
            print "verify: FAIL loop-asset batteries"
            red-verdict-exit $t.base 'batteries' 'loop-asset' ["nu" ".fabro/scripts/battery-runner.nu" "all"] ($res.stdout + $res.stderr)
        }
        print $"verify: PASS loop-asset batteries \(($secs)s\)"
    }
    # The web lane (work#1304) runs AFTER the Rust lanes, same first-red-
    # stops discipline — a mixed diff verifies both surfaces in one call.
    if $t.web {
        stage-web $t.base
    }
    print "verify: implementer stage green"
}

# Stage source (fabro-a9cc, v2): the engine-injected FABRO_STAGE env is
# authoritative inside a run (fork_stage_env.rs, fabro-6e7f); an explicit
# argument overrides it for local/manual use only.
def main [stage?: string] {
    let stage = (if ($stage == null or $stage == '') { null } else { $stage })
    let resolved = (
        if $stage != null {
            let env_stage = ($env | get -o FABRO_STAGE | default '')
            if ($env_stage != '') and ($env_stage != $stage) {
                print $"verify: WARN argument '($stage)' overrides injected FABRO_STAGE '($env_stage)' — manual use only"
            }
            $stage
        } else if (($env | get -o FABRO_STAGE | default '') != '') {
            $env.FABRO_STAGE
        } else {
            print 'verify: no stage — pass one (e.g. `just verify implementer`) or run inside a stage (FABRO_STAGE injected)'
            exit 2
        }
    )
    let src = (if $stage != null { 'argument' } else { 'FABRO_STAGE' })
    print $"verify: stage ($resolved) from ($src)"
    match $resolved {
        'implementer' => { stage-implementer }
        _ => {
            print $"verify: unknown stage '($resolved)' — v2 supports implementer"
            exit 2
        }
    }
}
