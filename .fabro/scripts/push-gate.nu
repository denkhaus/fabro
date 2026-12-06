#!/usr/bin/env nu
# Push gate for the local iterate/line-watch cycle (user directive
# 2026-09-17: NEVER push to the LINE branch while a pass runs; user
# correction 2026-09-21: the gate is BRANCH-SCOPED — only pushes to the
# line branch denkhaus can dirty a running pass's workspace or its run
# PRs. A push to another branch (a non-line branch, the Petri integration
# branch no run bases on until the W5 cutover) is always OPEN).
#
# A THIN CALLER of the claim-hold verdict door (denkhaus/work#1474):
# the classification — the active (non-terminal) runs of the full
# listing and the project's live claims that hold the line — is
# computed SERVER-SIDE (fabro-work's `gate_verdict`, served at
# `/api/v1/projects/fabro/gate-verdict`) and this script only prints
# the verdict. The retired nu mirror in terminal_status.nu is gone; a
# semantics change lands in the Rust seam alone and the door re-tests
# it.
#
# Door semantics (the decided ones the mirror carried, work#1446 and
# the 2026-11-13 incident): a parked human_needed run never blocks
# pushes by itself; a live claim on it does not block either — a
# DELIBERATE hold awaiting the operator's disposition, never work in
# flight (denkhaus/work#1591; the verdict names those holds in
# `parked` so the refusal can show them); a claim on another terminal
# run never blocks (the reconciler heals it); live claim states are
# granted / active / awaiting_merge.
#
# FAIL-CLOSED everywhere: an unreachable server, a missing auth entry,
# or an unreadable verdict body is REFUSED, never open. The CLI/server
# skew arm (denkhaus/work#1833) retired with the promotion — the server
# decodes its own rows, so there is no local classification left to
# skew; an undecodable response fails closed through the parse guard.
#
# Exit 0 = GATE OPEN (push allowed). Exit 1 = REFUSED (prints why).
# Usage: nu .fabro/scripts/push-gate.nu [--branch denkhaus]
#        [--server https://mirtuell.net]

def main [
    --branch: string = 'denkhaus'
    --server: string = 'https://mirtuell.net'
] {
    if $branch != 'denkhaus' {
        print $"GATE OPEN: ($branch) is not the line branch — the run gate is denkhaus-scoped \(2026-09-21)"
        exit 0
    }
    # The auth entry carries `token` for dev-token servers and
    # `access_token` for OAuth (short-lived — the workbench convention);
    # no entry fails the gate CLOSED.
    let auth = (try { open ~/.fabro/auth.json | get servers | get -o $server | default {} } catch { {} })
    let token = ($auth | get -o token | default ($auth | get -o access_token | default ''))
    if ($token | is-empty) {
        print $"GATE REFUSED: no auth entry for ($server) in ~/.fabro/auth.json — the verdict door is the gate's authority, never skip it"
        exit 1
    }
    # The one door read: the server's own classification over its ledger.
    # A non-2xx answer, an unreachable server, or a body that does not
    # parse all land in the catch — the gate refuses, never opens.
    let verdict = (try {
        http get --headers { Authorization: $"Bearer ($token)" } $"($server)/api/v1/projects/fabro/gate-verdict"
    } catch {|err|
        null
    })
    if ($verdict | is-empty) or ($verdict | get -o open | default null) == null {
        print $"GATE REFUSED: verdict door unreachable on ($server) — the gate fails closed, work#1474"
        exit 1
    }
    if not $verdict.open {
        let active = ($verdict | get -o active | default [])
        let blocking = ($verdict | get -o blocking | default [])
        let parked = ($verdict | get -o parked | default [])
        if ($active | length) > 0 {
            print $"GATE REFUSED: ($active | length) active runs: ($active | each {|r| $r | get -o run_id | default '-' } | str join ', ')"
        }
        if ($blocking | length) > 0 {
            print $"GATE REFUSED: ($blocking | length) live claims on project fabro — line work in flight:"
            for $c in $blocking {
                let pr = ($c | get -o prUrl | default '')
                let pr_note = (if ($pr | is-empty) { '' } else { ' ' + $pr })
                print $"  claim ($c | get -o claimId | default '-') ($c | get -o itemKey | default '-') [($c | get -o state | default '-')][run ($c | get -o runId | default '-')]($pr_note)"
            }
        }
        if ($parked | length) > 0 {
            # The holds the gate did NOT count (work#1591): named so the
            # operator can disposition them directly.
            print $"GATE REFUSED: ($parked | length) parked needs-human holds NOT counted — awaiting the operator's disposition:"
            for $c in $parked {
                print $"  claim ($c | get -o claimId | default '-') ($c | get -o itemKey | default '-') [($c | get -o state | default '-')][run ($c | get -o runId | default '-')]"
            }
        }
        if ($active | is-empty) and ($blocking | is-empty) {
            print 'GATE REFUSED: the door answered closed without naming a reason — treat as skew and re-run'
        }
        exit 1
    }
    let parked = ($verdict | get -o parked | default [])
    if ($parked | length) > 0 {
        print $"GATE OPEN: no active runs, no live claims — push allowed \((($parked | length)) parked needs-human holds await the operator's disposition: (($parked | each {|c| $c | get -o itemKey | default '-' } | str join ', ')))"
    } else {
        print 'GATE OPEN: no active runs, no live claims — push allowed'
    }
}
