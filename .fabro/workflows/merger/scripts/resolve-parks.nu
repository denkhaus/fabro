#!/usr/bin/env nu
# The merger's park-resolve stage (denkhaus/work#2329): the LLM-free
# closing stage of every merger lap. It settles EVERY resumable park to
# the terminal verdict the run's own conclusion recorded, through the
# run-resolve door (denkhaus/work#2081, the `run_resolve` grant declared
# in workflow.toml) — unconditionally, whatever verdict the park carries
# and whatever workflow parked it. Before this stage the parks were
# invisible to every gear: 106 blocked runs on 2026-12-16, 67 of them on
# a settled `merge=refused`, in no queue; the door took no lap.
#
# THE MERGER IS NO REAPER (ADR-0061 decisions 5 and 6): this stage
# settles parks to their RECORDED verdict and nothing else. It never
# archives and never deletes a run — the operator remains the only
# reaper. A park that recorded no verdict is left alone and NAMED in the
# lap output (the door's own `resolve_no_recorded_verdict`): the door
# never invents a verdict, and neither does this stage.
#
# THE PARK READ: the default `ps --json` listing (unarchived, active
# runs) filtered to the resumable park statuses. The read is a candidate
# narrowing only — the DOOR is the authority on what resolves (its typed
# refusals are skips, named below), the same division as the merge
# queue's (work#2167: the queue lists, the door refuses).
#
# FACT FAILURE DISCIPLINE (the standing rule): a door call that fails on
# transport FAILS THE STAGE — exit non-zero, the engine retries; the
# door is idempotent, a re-drive is gap-safe. The exceptions are the
# door's typed refusals naming a target it judged (not a park, an engine
# process running, no recorded verdict): those are skips, never failures.

use ../../../scripts/lib/work_channel.nu [server, ps-argv, run-resolve-argv, cli]

const CALLER = 'merger-park-resolve'

# The resumable park statuses, the `blocked(<reason>)` spellings the
# engine's `is_resumable_park` admits — the run-resolve door's set.
const PARK_REASONS = ['parked' 'soft_stop' 'quota_rate_limit']

# The run-resolve door's typed refusal codes (work#2081).
const RESOLVE_SKIP_CODES = ['resolve_not_a_park' 'resolve_engine_running']
const NO_VERDICT_CODE = 'resolve_no_recorded_verdict'

# Pure: the resumable park reason of one `ps --json` row, null when the
# row is no resumable park. Accepts the CLI's wire shape (`status` is the
# run status object: `kind` plus `blocked_reason`) and the shim's
# `blocked(<reason>)` kind spelling.
export def park-reason [row: record]: nothing -> any {
    if ($row | get -o archived | default false) { return null }
    let status = ($row | get -o status | default null)
    if $status == null { return null }
    let shape = ($status | describe)
    let reason = (if ($shape | str starts-with "record") {
        let kind = ($status | get -o kind | default '')
        if ($kind | str starts-with "blocked\(") {
            ($kind | str replace -r '^blocked\(' '' | str replace -r '\)$' '')
        } else if $kind == 'blocked' {
            ($status | get -o blocked_reason | default '')
        } else {
            ''
        }
    } else {
        ''
    })
    if ($reason in $PARK_REASONS) { $reason } else { null }
}

# Pure: the resumable park candidates of one listing, oldest first (the
# listing arrives newest first; the oldest park settles first).
export def park-rows [rows: list<any>]: nothing -> list<any> {
    $rows
    | each {|row| {run_id: ($row | get -o run_id), reason: (park-reason $row)} }
    | where reason != null
    | reverse
}

# One run-resolve drive: returns 'resolved', 'no_verdict', or 'skipped'.
def resolve-park [srv: string, run_id: string]: nothing -> string {
    let res = (cli $CALLER (run-resolve-argv $srv $run_id))
    if $res.exit_code != 0 {
        let err = ($res.stderr | str trim)
        # One token list, case-folded — no boolean operators (nu 0.117
        # deprecates them in expression position).
        if ($err | str lowercase | str contains $NO_VERDICT_CODE) {
            return 'no_verdict'
        }
        let skippable = ($RESOLVE_SKIP_CODES | any {|token| ($err | str lowercase | str contains $token) })
        if $skippable {
            return 'skipped'
        }
        print -e $"($CALLER): run resolve failed for ($run_id): ($err | str substring 0..240)"
        exit 1
    }
    let parsed = (try { $res.stdout | from json } catch { null })
    if not (($parsed | describe | str starts-with "record") and (($parsed | get -o park_settled | default false) == true)) {
        return 'skipped'
    }
    print $"($CALLER): resolved park ($run_id) -> ($parsed | get -o terminal_status | default '?') \(its recorded terminal verdict, work#2329\)"
    'resolved'
}

def main []: nothing -> nothing {
    let srv = (server $CALLER)
    # The park read: HARD (a failed read fails the stage).
    let res = (cli $CALLER (ps-argv $srv))
    if $res.exit_code != 0 {
        print -e $"($CALLER): run listing read failed: ($res.stderr | str trim | str substring 0..240)"
        exit 1
    }
    let rows = (try { $res.stdout | from json } catch { null })
    if not ((($rows | describe) | str starts-with "list") or (($rows | describe) | str starts-with "table")) {
        print -e $"($CALLER): run listing stdout is not the run list"
        exit 1
    }
    let parks = (park-rows $rows)
    if ($parks | is-empty) {
        print $"($CALLER): no resumable park waits — nothing to resolve"
        return
    }

    mut resolved = []
    mut no_verdict = []
    mut skipped = []
    for park in $parks {
        let outcome = (resolve-park $srv $park.run_id)
        if $outcome == 'resolved' {
            $resolved = ($resolved | append $park.run_id)
        } else if $outcome == 'no_verdict' {
            $no_verdict = ($no_verdict | append $park.run_id)
        } else {
            $skipped = ($skipped | append $park.run_id)
        }
    }
    # The lap output names every park the stage did NOT settle: a park
    # without a recorded verdict is the operator's to disposition (the
    # retry or operator doors), and a skipped one the door judged.
    for run_id in $no_verdict {
        print $"($CALLER): park ($run_id) recorded no terminal verdict — left alone, the door never invents one \([($NO_VERDICT_CODE)]\)"
    }
    for run_id in $skipped {
        print $"($CALLER): park candidate ($run_id) was not resolved — the door refused it, see its typed code above"
    }
    print $"($CALLER): parks resolved \(($resolved | length)\) \([($no_verdict | length)] without a recorded verdict, \(($skipped | length)\) refused by the door\) of \(($parks | length)\) resumable park\(s\)"
}
