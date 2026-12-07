#!/usr/bin/env nu
# Smoke test for ts-client-regen.nu — the post-review TS-client regen
# stage (denkhaus/work#1758, demand 2): the pure diff-scoped verdict
# plus the full-script arms through the channel shim. The
# regen-EXECUTION arms (generate failure, green regen) need bun; they
# loudly skip where bun is absent (the likec4-fixtures host-only
# precedent) — the skip, fresh, and package-absent arms need no bun.
# The `source` const resolves against THIS file's directory, so the
# script runs from any cwd:
#   nu .fabro/workflows/develop/scripts/ts-client-regen-smoke.nu

const REGEN = "ts-client-regen.nu"
const SCRIPTS_DIR = (path self | path dirname)
source $REGEN

# The shared smoke harness (denkhaus/work#1109): the fail-log marker
# gate, the shim env fixtures, the run-shaped repo builder, and the
# drive wrapper live in .fabro/scripts/lib/ — this smoke is a consumer,
# never a re-implementation.
use ../../../scripts/lib/smoke_harness.nu [
    start-fail-log, fail, end-fail-gate, fresh-work-state, run-shaped-repo, drive
]

load-env {SMOKE_FAIL_LOG: (start-fail-log 'ts-client-regen-smoke')}

# --- The pure verdict (both demand-2 arms plus the fresh split) --------
# No-spec diff: the zero-cost skip arm — non-API runs pay nothing.
if (regen-verdict false []) != "skip" {
    fail "a no-spec diff must skip (the zero-cost arm)"
}
if (regen-verdict false ["lib/packages/fabro-api-client/src/api/x.ts"]) != "skip" {
    fail "a client-only diff must still skip — the spec gate is the only trigger"
}
# Spec-only diff (the red-first probe shape): the client is stale.
if (regen-verdict true []) != "regen" {
    fail "a spec-only diff must regen — the client is stale"
}
# Spec + client in the diff: the in-run regen landed, the step skips.
if (regen-verdict true ["lib/packages/fabro-api-client/src/models/x.ts"]) != "fresh" {
    fail "a spec+client diff must read fresh — the in-run regen landed"
}
# The client-path filter (src-scoped, slash-anchored): the generated
# tree counts; a lookalike package, a root file, and foreign paths
# never do.
let filtered = (client-paths [
    "lib/packages/fabro-api-client/src/api/x.ts"
    "lib/packages/fabro-api-client-twin/src/x.ts"
    "lib/packages/fabro-api-client/package.json"
    "lib/main.rs"
])
if ($filtered | length) != 1 {
    fail $"the client-path filter must keep exactly the generated file: ($filtered | to json -r)"
}
if ($filtered | first) != "lib/packages/fabro-api-client/src/api/x.ts" {
    fail $"the client-path filter kept the wrong path: ($filtered | to json -r)"
}
if ((client-paths []) | is-not-empty) { fail "the client-path filter on an empty diff is empty" }

# --- The full-script arms through the channel shim ----------------------
# Each arm gets its own run-shaped repo (the run-base anchor reads the
# branch) and its own shim state; the drive wrapper pins the exit code,
# stdout, and the shim log.

const RUN_ID = "01SMOKE0000000000000000000"

# Add the spec path to the repo's run diff (committed after the fixture
# checkpoint, so it shows in `git diff <run-base>`), optionally with a
# client file and/or a fake client package.
def arm-repo [
    repo: string,
    --with-client-file,
    --generate: string = '',
    --typecheck: string = 'exit 0'
]: nothing -> nothing {
    mkdir ($repo | path join 'docs' 'public' 'api-reference')
    "openapi: 3.1.0" | save -f ($repo | path join 'docs' 'public' 'api-reference' 'fabro-api.yaml')
    if $with_client_file {
        mkdir ($repo | path join 'lib' 'packages' 'fabro-api-client' 'src')
        "export {}" | save -f ($repo | path join 'lib' 'packages' 'fabro-api-client' 'src' 'index.ts')
    }
    if not ($generate | is-empty) {
        let dir = ($repo | path join 'lib' 'packages' 'fabro-api-client')
        mkdir $dir
        {name: "fake-client", private: true, scripts: {generate: $generate, typecheck: $typecheck}}
        | to json
        | save -f ($dir | path join 'package.json')
    }
    git -C $repo add -A
    git -C $repo commit -qm "spec fixture commit"
}

# The observations the shim state recorded (the failure arm's channel).
def recorded-observations [state: string]: nothing -> list<any> {
    open --raw $state | from json | get -o observations | default []
}

let orig_cwd = (pwd)
let script = ($SCRIPTS_DIR | path join "ts-client-regen.nu")

# (a) No-spec arm: a non-API run skips at ZERO cost — exit 0, the skip
# line, and not a single channel observation.
let repo_skip = (run-shaped-repo $RUN_ID "an unrelated implementing change")
try {
    cd $repo_skip
    let state = ($repo_skip | path join 'skip-state.json')
    fresh-work-state $state "Any title"
    let run = (drive $script $state [] $RUN_ID '')
    if $run.exit_code != 0 {
        fail $"the no-spec arm must exit 0: ($run.stderr | str substring 0..300)"
    }
    if not ($run.stdout | str contains "skip") {
        fail $"the no-spec arm must say it skipped: ($run.stdout | str substring 0..300)"
    }
    if ((recorded-observations $state) | length) != 0 {
        fail "the no-spec arm must record ZERO observations — the skip is free"
    }
} finally {
    cd $orig_cwd
    rm -rf $repo_skip
}

# (b) Fresh arm: spec AND client files in the diff — the in-run regen
# landed, the step skips, no observation, no generate run (no package
# exists to run).
let repo_fresh = (run-shaped-repo $RUN_ID "the implementing change")
try {
    cd $repo_fresh
    arm-repo $repo_fresh --with-client-file
    let state = ($repo_fresh | path join 'fresh-state.json')
    fresh-work-state $state "Any title"
    let run = (drive $script $state [] $RUN_ID '')
    if $run.exit_code != 0 {
        fail $"the fresh arm must exit 0: ($run.stderr | str substring 0..300)"
    }
    if not ($run.stdout | str contains "already carries regenerated client files") {
        fail $"the fresh arm must name the fresh verdict: ($run.stdout | str substring 0..300)"
    }
    if ((recorded-observations $state) | length) != 0 {
        fail "the fresh arm must record ZERO observations — nothing failed"
    }
} finally {
    cd $orig_cwd
    rm -rf $repo_fresh
}

# (c) Package-absent arm: a spec-only diff with no client package in
# reach — the regen arm routes in, cannot run, records the
# deferred-action painpoint, and STILL exits green (the reporter must
# report; the chain adjudicates).
let repo_absent = (run-shaped-repo $RUN_ID "the implementing change")
try {
    cd $repo_absent
    arm-repo $repo_absent
    let state = ($repo_absent | path join 'absent-state.json')
    fresh-work-state $state "Any title"
    let run = (drive $script $state [] $RUN_ID '')
    if $run.exit_code != 0 {
        fail $"the package-absent arm must exit 0 — the failure arm records, never reds: ($run.stderr | str substring 0..300)"
    }
    if not ($run.stderr | str contains "could not run") {
        fail $"the package-absent arm must name the failure on stderr: ($run.stderr | str substring 0..300)"
    }
    let facts = (recorded-observations $state)
    if ($facts | length) != 1 {
        fail $"the package-absent arm records exactly one observation: ($facts | to json -r)"
    }
    if $facts.0.category != "painpoint" {
        fail $"the failure observation is a painpoint: ($facts.0 | to json -r)"
    }
    if not ($facts.0.text | str contains "deferred-action:") {
        fail $"the failure observation is the deferred-action channel: ($facts.0.text | str substring 0..160)"
    }
} finally {
    cd $orig_cwd
    rm -rf $repo_absent
}

# The bun-dependent arms: the regen EXECUTION paths need bun (the fake
# package's scripts run through it). Loudly skipped where bun is absent.
if (which bun | is-empty) {
    print "ts-client-regen-smoke: bun absent — the generate-failure and green-regen arms skip loudly (host-only, the likec4-fixtures precedent)"
} else {
    # (d) Generate-failure arm: the regen runs and FAILS — the
    # deferred-action painpoint records, exit 0.
    let repo_fail = (run-shaped-repo $RUN_ID "the implementing change")
    try {
        cd $repo_fail
        arm-repo $repo_fail --generate "exit 7"
        let state = ($repo_fail | path join 'fail-state.json')
        fresh-work-state $state "Any title"
        let run = (drive $script $state [] $RUN_ID '')
        if $run.exit_code != 0 {
            fail $"the generate-failure arm must exit 0: ($run.stderr | str substring 0..300)"
        }
        let facts = (recorded-observations $state)
        if ($facts | length) != 1 {
            fail $"the generate-failure arm records exactly one observation: ($facts | to json -r)"
        }
        if $facts.0.category != "painpoint" {
            fail $"the generate failure is a painpoint: ($facts.0 | to json -r)"
        }
        if not ($facts.0.text | str contains "bun run generate failed") {
            fail $"the generate failure names the failing command: ($facts.0.text | str substring 0..160)"
        }
    } finally {
        cd $orig_cwd
        rm -rf $repo_fail
    }

    # (e) Green-regen arm — the demand-2 close criterion's red-first
    # probe: a spec-ONLY diff (the client is stale), a package whose
    # generate writes a file. The regen runs, the file lands in the
    # worktree (what the stage checkpoint commits and pushes to the run
    # branch), no observation records.
    let repo_ok = (run-shaped-repo $RUN_ID "the implementing change")
    try {
        cd $repo_ok
        arm-repo $repo_ok --generate "touch regen.marker"
        let state = ($repo_ok | path join 'ok-state.json')
        fresh-work-state $state "Any title"
        let run = (drive $script $state [] $RUN_ID '')
        if $run.exit_code != 0 {
            fail $"the green-regen arm must exit 0: ($run.stderr | str substring 0..300)"
        }
        if not ($run.stdout | str contains "regenerated") {
            fail $"the green regen must name the regenerated files: ($run.stdout | str substring 0..300)"
        }
        if not (($repo_ok | path join 'lib' 'packages' 'fabro-api-client' 'regen.marker') | path exists) {
            fail "the green regen must leave its output in the worktree — the checkpoint's payload"
        }
        if ((recorded-observations $state) | length) != 0 {
            fail "the green regen records NO observation — the deferred-action fires only when the step cannot run"
        }
        let dirty = (git -C $repo_ok status --porcelain -- lib/packages/fabro-api-client | lines | compact)
        if ($dirty | length) != 1 {
            fail $"the green regen leaves exactly its output file dirty for the checkpoint: ($dirty | to json -r)"
        }
    } finally {
        cd $orig_cwd
        rm -rf $repo_ok
    }
}

# The fail gate (see the harness note above): a fail inside the e2e try
# printed and was caught — the marker file is what the battery reads.
end-fail-gate
print "ts-client-regen-smoke: ok — the diff-scoped verdict (skip/fresh/regen) plus the full-script arms through the channel shim (no-spec zero cost, fresh skip, package-absent failure record, generate failure, green regen)"

# Sourcing ts-client-regen.nu imports its `def main`; nu auto-invokes it
# after the top level runs — exit explicitly so the smoke never reaches it.
exit 0
