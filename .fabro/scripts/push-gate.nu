#!/usr/bin/env nu
# Push gate for the local iterate/line-watch cycle (user directive
# 2026-09-17: NEVER push to the LINE branch while a pass runs; user
# correction 2026-09-21: the gate is BRANCH-SCOPED — only pushes to the
# line branch denkhaus can dirty a running pass's workspace or its run
# PRs. A push to another branch (a non-line branch, the Petri integration
# branch no run bases on until the W5 cutover) is always OPEN).
#
# Two conditions, both must hold for OPEN on the line branch:
#   (a) NO active run on the production server — status.kind terminal
#       per lib/terminal_status.nu (succeeded/failed/human_needed/dead,
#       both canceled spellings accepted; work#1446 decided semantics,
#       Jev pre-screen 2026-11-18 terminal_not_blocking: a run parked
#       human_needed NEVER blocks pushes by itself). The read is
#       `ps --all`: plain ps scopes to the server's own is_active set,
#       which hides a parked run entirely — the gate classifies kinds
#       itself over the full listing, so a server-side scoping change
#       cannot silently flip the verdict (the 2026-09-17 violation
#       class: a string compare against 'running' silently passed).
#       NOTE: fabro ps --json carries status as {"kind": "..."}.
#       A row the LOCAL CLI cannot decode arrives as {run_id, undecodable:
#       true, error, raw} (CLI newer than the server — a deploy window
#       installs the tip CLI first). Such rows are the SKEW verdict, never
#       active runs: the gate refuses and names both build identities and
#       the remedy (denkhaus/work#1833, the 760-phantom-runs refusal).
#   (b) NO live work claim of an ACTIVE run on the line's project (ADR-0032
#       phase 3, e829 grill fork 4, settled 2026-10-21; terminal-aware
#       2026-11-13; kind-aware per work#1446): the claim arm is the sole
#       holder of "work is genuinely in flight" — a claim blocks while
#       its run is still working, and STILL blocks on a parked
#       human_needed run (the claim holds until the adjudicator's
#       verdict; the reconciler releases only a refused verdict,
#       work#1072/#1419). Claims on the other terminal runs (succeeded/
#       failed/dead) do not block — the reconciler heals them (work_reconciler:
#       "run status is the truth"), never the gate's to wait on. The
#       2026-11-13 incident: a FAILED run's orphan claim held the trunk
#       for an hour with nothing in flight. The merger-era note: awaiting_merge
#       claims of terminal runs no longer block either — the merger
#       rebases base-first and its own gear run is ACTIVE during every
#       sweep, so condition (a) owns that race. A claim whose run cannot
#       be resolved fails the gate CLOSED. An unreachable claims view
#       fails the gate CLOSED.
#
# Exit 0 = GATE OPEN (push allowed). Exit 1 = REFUSED (prints why).
# Usage: nu .fabro/scripts/push-gate.nu [--branch denkhaus]
#        [--server https://mirtuell.net]

use lib/terminal_status.nu [gate-classification]

# The build identity of the local CLI and the server it lists, for the
# skew refusal (denkhaus/work#1833). Reads `fabro version --server` once
# and keeps ONLY version and git_sha — the report also carries the server
# address, which the gate never echoes.
def gate-build-identity [server: string]: nothing -> record {
    let report = (do { ^fabro version --server $server --json } | complete)
    let parsed = (if $report.exit_code == 0 { $report.stdout | from json } else { {} })
    let client = ($parsed | get -o client | default {})
    let remote = ($parsed | get -o server | default {})
    let spell = {|v| $"($v | get -o version | default 'unknown') \(git ($v | get -o git_sha | default '?'))" }
    {client: (do $spell $client), server: (do $spell $remote)}
}

def main [
    --branch: string = 'denkhaus'
    --server: string = 'https://mirtuell.net'
] {
    if $branch != 'denkhaus' {
        print $"GATE OPEN: ($branch) is not the line branch — the run gate is denkhaus-scoped \(2026-09-21)"
        exit 0
    }
    # (c) RETIRED 2026-10-26 (cutover stage 5, denkhaus/work#988): the
    # .seeds integrity arm. The tracker moved to work items
    # (denkhaus/work; .seeds deleted in the same change, its archive at
    # denkhaus/work/archive/denkhaus-fabro/) — the 2026-10-14 duplicate-id
    # class is structurally gone: item identity is GitHub's issue number,
    # and the importer's parity report plus the verify gateway own the
    # one-time equivalence proof. Re-checks live in the claims view below.
    let ps = (do { ^fabro ps --server $server --all --json } | complete)
    if $ps.exit_code != 0 {
        print $"GATE REFUSED: fabro ps failed — ($ps.stderr | str substring 0..200)"
        exit 1
    }
    let runs = ($ps.stdout | from json)
    # (b) live claims on the line's project (e829 fork 4): granted /
    # active / awaiting_merge. The auth entry carries `token` for
    # dev-token servers and `access_token` for OAuth (short-lived — the
    # workbench convention); an unreachable claims view fails CLOSED.
    let auth = (open ~/.fabro/auth.json | get servers | get -o $server | default {})
    let token = ($auth | get -o token | default ($auth | get -o access_token | default ''))
    if ($token | is-empty) {
        print $"GATE REFUSED: no auth entry for ($server) in ~/.fabro/auth.json — the claims view is the gate's authority, never skip it"
        exit 1
    }
    let claims = (try {
        http get --headers { Authorization: $"Bearer ($token)" } $"($server)/api/v1/projects/fabro/claims" | get -o data | default []
    } catch {|err|
        null
    })
    if $claims == null {
        print $"GATE REFUSED: claims view unreachable on ($server) — the gate fails closed, e829 fork 4"
        exit 1
    }
    # The one classification (work#1446): pure over the captured door
    # JSON, pinned in lane-commons-fixtures.nu families 7a-7c.
    let verdict = (gate-classification $runs $claims)
    let active = ($verdict | get active)
    let blocking = ($verdict | get blocking)
    # CLI/server skew (denkhaus/work#1833): undecodable rows are their
    # own refusal — never listed as active runs. One version read for the
    # message; only build identity fields are printed (version, git_sha),
    # never the server address or anything the auth store holds.
    let skew = ($verdict | get skew)
    if ($skew != null) {
        let versions = (gate-build-identity $server)
        print $"GATE REFUSED: CLI/server skew — ($skew.count) of ($runs | length) run rows were undecodable \(nothing is listed as active)"
        print $"  decode errors: ($skew.errors | each {|e| $e | str trim } | str join ' | ')"
        print $"  cli version:    ($versions.client)"
        print $"  server version: ($versions.server)"
        print '  remedy: run the gate with a CLI that matches the server build, or deploy so the versions match'
        exit 1
    }
    if ($active | length) > 0 {
        print $"GATE REFUSED: ($active | length) active runs: ($active | each {|r| $r.run_id } | str join ', ')"
        if ($blocking | length) > 0 { print $"also ($blocking | length) live claims" }
        exit 1
    }
    if ($blocking | length) > 0 {
        print $"GATE REFUSED: ($blocking | length) live claims on project fabro — line work in flight:"
        for $c in $blocking {
            let pr = ($c | get -o pr_url | default '')
            let pr_note = (if ($pr | is-empty) { '' } else { ' ' + $pr })
            print $"  claim ($c | get -o claim_id | default '-') ($c | get -o item_key | default '-') [($c | get -o state)]($pr_note)"
        }
        exit 1
    }
    print 'GATE OPEN: no active runs, no live claims — push allowed'
}
