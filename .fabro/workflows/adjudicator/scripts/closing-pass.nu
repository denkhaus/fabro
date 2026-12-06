#!/usr/bin/env nu
# The adjudicator closing pass (ADR-0039 stage E, denkhaus/work#1107):
# the LLM-free second half of pass two. Two verdict-flipped queue reads
# are the worklist; every entry whose run claimed a work item CLOSES it
# — the claim lands through the door (the adjudicator is the only
# closer, decision 6):
#
#   - `closable = enabled` (the merger's settled verdict): the run
#     merged — the close is merge-complete;
#   - `merge = verified` (work#1968, decision 6's second arm): the
#     agent pass's blocked review verified the run's park as already
#     landed or stale. The agent pass closes the item in the same
#     response; this sweep is the retry — a close the radius deferred,
#     or one the pass never reached (a failed response), would
#     otherwise strand a run that already left the queue.
#
# A verified run whose item is already closed answers
# [close_no_live_claim]: done, like every other settled entry.
#
# IDEMPOTENCE IS THE DOOR'S OWN ERROR CODES (gap-safe, no prose
# matching — fabro #1118): the door's refusals carry stable codes the
# CLI renders as ` [code]` at the detail's end; the pass matches the
# code, never the prose:
#   - [close_no_live_claim] -> already closed (a previous pass or the
#                              user); done, not a failure.
#   - [close_radius_open]   -> the radius holds open items; the close
#                              waits, the next pass retries.
#   - 200                   -> landed; the item earned its close.
# Any OTHER non-zero exit fails the stage (the standing fact-failure
# discipline: never absorb a failed write).
#
# THE RADIUS PRE-CHECK IS THE DEFERRAL (work#1450): before every close
# attempt the pass reads the item's closure radius through the ADR-0038
# read door and SKIPS the attempt while it holds open items — the
# tracker radius IS the deferral state, so a radius-blocked close stops
# churning every pass (no attempt, no `updated` bump). The
# [close_radius_open] refusal arm stays as the race fallback: the read
# and the door check are not one transaction.

use ../../../scripts/lib/work_channel.nu [server, work-close-argv, work-radius-argv, cli, read-queue-hard, emit-envelope]

const CALLER = 'adjudicator-closing-pass'
const FIELD = 'closable'
const VERDICT = 'enabled'
const WORKFLOW = 'develop'

# The radius pre-check read (work#1450): the OPEN work items linked to
# the item's observations — the tracker's own deferral state for the
# close. HARD on transport AND parse failure: the read feeds the skip
# decision, and a parse failure silently read as "no radius" would
# revert the guard to per-pass churn (the deliberate deviation from the
# fast-path's read-radius, whose [] parse arm fits its park arm; #1132
# keeps each pass's failure policy beside the pass).
def read-radius-hard [srv: string, project: string, work_item: string]: nothing -> list<any> {
    let res = (cli $CALLER (work-radius-argv $srv $project $work_item))
    if $res.exit_code != 0 {
        print -e $"($CALLER): work radius failed for ($work_item): ($res.stderr | str trim | str substring 0..240)"
        exit 1
    }
    let parsed = (try { $res.stdout | from json } catch { null })
    if ($parsed | describe | str starts-with "record") {
        $parsed | get -o radius | default []
    } else {
        print -e $"($CALLER): work radius returned no record for ($work_item) — a silent empty would revert the guard to churn"
        exit 1
    }
}

def main [--smoke]: nothing -> nothing {
    let srv = (server $CALLER)
    let merged = (read-queue-hard $CALLER $FIELD $WORKFLOW $VERDICT)
    let verified = (read-queue-hard $CALLER 'merge' $WORKFLOW 'verified')
    let entries = ($merged | append $verified)
    # Only entries with BOTH decoration halves can close: the work item
    # names the target, the project scopes the close (work#1113 — the
    # project rides the entry, never a hardcode).
    let closable = ($entries | where {|e|
        ($e | get -o work_item | default '') != '' and ($e | get -o project | default '') != ''
    })
    print $"($CALLER): \(($closable | length)\) of them carry a claimable work item"

    mut landed = []
    mut radius_deferred = []
    mut open_radius = []
    mut already_closed = []
    for entry in $closable {
        let run_id = $entry.run.id
        let work_item = $entry.work_item
        let project = $entry.project
        # The pre-check: defer while the radius holds open items — no
        # close attempt, no churn; the door's own refusal would bump
        # `updated` every pass (work#1418's live specimen).
        let rad = (read-radius-hard $srv $project $work_item)
        if not ($rad | is-empty) {
            $radius_deferred = ($radius_deferred | append $work_item)
            continue
        }
        let reason = (if ($entry.verdict? | default '') == 'verified' {
            $"verified by the adjudicator \(run ($run_id) merge=verified, work#1968\)"
        } else {
            $"landed via merger \(run ($run_id) closable=enabled\)"
        })
        let res = (cli $CALLER (work-close-argv $srv $project $work_item $reason))
        let stderr = ($res.stderr | str trim)
        if $res.exit_code == 0 {
            $landed = ($landed | append $work_item)
            print $"($CALLER): landed ($work_item) \(run ($run_id)\)"
        } else if ($stderr | str contains '[close_no_live_claim]') {
            $already_closed = ($already_closed | append $work_item)
        } else if ($stderr | str contains '[close_radius_open]') {
            $open_radius = ($open_radius | append $work_item)
        } else {
            print -e $"($CALLER): work close failed for ($work_item): ($stderr | str substring 0..300)"
            exit 1
        }
    }

    print $"($CALLER): landed \(($landed | length)\), radius-deferred \(($radius_deferred | length)\), radius-open \(($open_radius | length)\) \(race fallback\), already-closed \(($already_closed | length)\)"
    let closing = {
        landed: $landed,
        radius_deferred: $radius_deferred,
        radius_open: $open_radius,
        already_closed: $already_closed,
    }
    emit-envelope 'Closing pass done' 'closing' $closing $smoke
}
