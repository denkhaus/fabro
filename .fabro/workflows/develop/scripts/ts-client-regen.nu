#!/usr/bin/env nu
# The post-review TS-client regen stage (denkhaus/work#1758, demand 2 —
# the demand-1 toolset and the demand-3 prompt arm already landed; see
# the item's 2026-12-07 correction): a deterministic command step
# between the reviewer's Approved verdict and the reporter. The
# implementer prompt regenerates the generated TS client in-run
# (operator decision 2026-11-29), but a dropped or failed in-run regen
# stranded a manual host step on every spec change (run
# 01M8J7ARNM933J51MMYP6962JG); this stage is the net. Diff-scoped, so
# non-API runs pay nothing at runtime, and a regen's worktree changes
# ride THIS stage's checkpoint — the engine commits and pushes the run
# branch before the run exits (run_branch.push), so both the
# gear-created PR path and a supervisor-created PR (work#1753) carry a
# complete client.
#
# Arms (the pure verdict is regen-verdict, pinned by
# ts-client-regen-smoke.nu):
#   skip  — the spec is not in the run diff: one line, exit 0 (zero
#           cost, no tooling touched);
#   fresh — the spec changed AND the run diff already carries generated
#           client files under src/ (the in-run regen landed): one line,
#           exit 0;
#   regen — the spec changed with NO client file in the diff (the
#           client is stale): `bun run generate` + `bun run typecheck`
#           in lib/packages/fabro-api-client; a green regen leaves the
#           changed files in the worktree for the stage checkpoint.
# The step cannot run (generate/typecheck failure, package absent):
# the deferred-action painpoint observation records — demand 3's
# failure arm, never on a ran regen — and the stage stays green (the
# reporter must still report; the chain adjudicates the painpoint).

# Shared lane-script modules (denkhaus/work#1108): the run-base anchor.
# The observation door is used only in the failure arm, through the
# same work channel every lane script shares.
use ../../../scripts/lib/run_anchor.nu
use ../../../scripts/lib/work_channel.nu

const SPEC_PATH = "docs/public/api-reference/fabro-api.yaml"
const CLIENT_DIR = "lib/packages/fabro-api-client"
# The GENERATED output tree (`generate -o src`, apiPackage/modelPackage
# below it) — the in-run regen's fingerprint. Slash-anchored and
# src-scoped: a lookalike package, or a non-generated file in the
# package root (package.json, openapitools.json), never counts as a
# regenerated client.
const CLIENT_SRC_PREFIX = "lib/packages/fabro-api-client/src/"

# Pure: the arm over the run diff's changed paths. 'skip' when the spec
# is untouched (non-API run — zero cost), 'fresh' when the diff already
# carries client files (the in-run regen landed), 'regen' when the spec
# changed with no client file in the diff (the client is stale).
# Pure on purpose: the smoke tables it without git or bun.
def regen-verdict [spec_in_diff: bool, client_paths: list<string>]: nothing -> string {
    if not $spec_in_diff {
        "skip"
    } else if ($client_paths | is-empty) {
        "regen"
    } else {
        "fresh"
    }
}

# The run diff's changed paths ([] on any git failure — the skip arm is
# the fail-safe: a broken read never triggers a regen).
def diff-paths [base: string]: nothing -> list<string> {
    let res = (do { git diff --name-only $base } | complete)
    if $res.exit_code != 0 { return [] }
    $res.stdout | lines | compact
}

# Pure: the changed paths that are GENERATED client files (the in-run
# regen's fingerprint). Prefix-anchored WITH the trailing slash under
# src/, so a lookalike package or a non-generated package-root file
# never counts as a regenerated client.
def client-paths [paths: list<string>]: nothing -> list<string> {
    $paths | where {|p| $p | str starts-with $CLIENT_SRC_PREFIX}
}

# The failure arm (demand 3): the deferred-action painpoint fires ONLY
# when the step cannot run. Advisory by design (the skip-painpoint
# convention): the record rides the same channel the failure just used,
# so its own failure never fails the stage — the stderr line above it
# stays the record of note. Plain-string concatenation throughout: the
# text carries parentheses and a command line, never an interpolation.
def failure-record [why: string]: nothing -> nothing {
    print -e ("ts-client-regen: the regen step could not run — " + $why)
    let text = ("deferred-action: regenerate the fabro-api TypeScript client post-hoc on the run branch (cd lib/packages/fabro-api-client && bun run generate && bun run typecheck) — the post-review regen step failed: " + $why)
    let res = (try { work_channel observation-record 'ts-client-regen' 'painpoint' $text } catch { null })
    if ($res == null) or ($res.exit_code != 0) {
        print -e 'ts-client-regen: the failure painpoint record failed (advisory) — the stderr line above stays the record of note'
    }
}

# The regen arm: generate + typecheck in the client package. True when
# both ran green (the worktree carries whatever changed — the stage
# checkpoint commits and pushes it); false after recording the
# deferred-action painpoint. cwd is restored on every path so the
# caller's git reads stay repo-rooted.
def run-regen []: nothing -> bool {
    let pkg = ($CLIENT_DIR | path join "package.json")
    if not ($pkg | path exists) {
        failure-record ("the client package is absent at " + $pkg)
        return false
    }
    let root = (pwd)
    cd $CLIENT_DIR
    let gen = (do { bun run generate } | complete)
    if $gen.exit_code != 0 {
        cd $root
        failure-record ("bun run generate failed: " + ($gen.stderr | str trim | str substring 0..240))
        return false
    }
    let tc = (do { bun run typecheck } | complete)
    cd $root
    if $tc.exit_code != 0 {
        failure-record ("bun run typecheck failed after a green generate: " + ($tc.stderr | str trim | str substring 0..240))
        return false
    }
    true
}

def main []: nothing -> nothing {
    let anchor = (do -i { run_anchor run-base } | default {base: "HEAD", short: "", grounded: false})
    let paths = (diff-paths $anchor.base)
    let client_paths = (client-paths $paths)
    let verdict = (regen-verdict ($SPEC_PATH in $paths) $client_paths)
    if $verdict == "skip" {
        print "ts-client-regen: skip — the spec is not in the run diff (zero cost)"
        return
    }
    if $verdict == "fresh" {
        print "ts-client-regen: skip — the run diff already carries regenerated client files"
        return
    }
    if not (run-regen) { return }
    let changed = (do { git status --porcelain -- $CLIENT_DIR } | complete)
    let n = ($changed.stdout | lines | compact | length)
    print ("ts-client-regen: regenerated — " + ($n | into string) + " client files changed in the worktree; the stage checkpoint commits and pushes them to the run branch")
}
