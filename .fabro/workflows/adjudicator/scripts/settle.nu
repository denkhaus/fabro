#!/usr/bin/env nu
# The adjudicator settle stage (work#1906): the LLM-free filter between
# the agent pass's visits. The 2026-12-03 incident: the agent pass
# re-parked ONE run 18 times across 20 generations (25 mentions) — the
# prose advance rule (the work#1615 shape) did not hold for parks. This
# stage makes the per-lap settle mechanical: the engine feeds the fast
# path's adjudication record to stdin (stdin_source=
# "context.output.adjudication"); the stage reads its OWN lap's
# observation notes through the door — every `verdict:` and
# `parked-fork:` note names its settled run as the first ULID-shaped
# token — drops every packet whose run a note settled, and re-serves
# the filtered record. The agent can no longer SEE a settled packet.
#
# The queue-level behavior is untouched: parked runs re-enter NEXT lap
# (the settling notes live on this run only), and the reconcile stage
# stays the truth record — a hole (a packet the agent left unsettled)
# still takes the soft exit.
#
# Routing (GRAPH CONTRACT, byte-for-byte): "Settled, next" re-serves
# the filtered record to the agent pass; "Queue settled" and "Batch
# done, queue not empty" route onward when the filter emptied the
# batch, re-serving nothing (no reader of an empty list).
# Fact-failure discipline: a failed door read or a missing stdin record
# fails the stage (exit 1, the engine retries); a note without a
# parseable run id settles nothing (fail-open per note).

use ../../../scripts/lib/work_channel.nu [
    server, cli, observation-list-argv, emit-envelope
]

const CALLER = 'adjudicator-settle'

# ULID-shaped token: 26 chars, Crockford base32 (no I/L/O/U).
const ULID_RE = '^[0-9A-HJKMNP-TV-Z]{26}$'

# The note heads that settle a packet (the adjudicate prompt's
# observation duty — every mark or park response records one).
const SETTLING_HEADS = ['verdict:' 'parked-fork:']

# The note text's first ULID-shaped token: the settled run.
def first-ulid [text: string]: nothing -> any {
    let ids = ($text | split row -r '[^0-9A-HJKMNP-TV-Z]' | where {|t| ($t =~ $ULID_RE)})
    if ($ids | is-empty) { null } else { $ids.0 }
}

# The run ids the lap's own notes settled: qualifying note heads only,
# the first ULID token each, deduplicated.
def settled-ids [observations: list<any>]: nothing -> list<string> {
    $observations
    | where {|o| ($o.category? == 'note')}
    | each {|o| ($o.text | str trim)}
    | where {|t| ($SETTLING_HEADS | any {|head| ($t | str starts-with $head)})}
    | each {|t| (first-ulid $t)}
    | where {|id| $id != null}
    | uniq
}

def read-own-notes [own_run: string]: nothing -> list<any> {
    let srv = (server $CALLER)
    let res = (cli $CALLER (observation-list-argv $srv $own_run))
    if $res.exit_code != 0 {
        print -e $"($CALLER): observation list failed for ($own_run): ($res.stderr | str trim | str substring 0..240)"
        exit 1
    }
    let parsed = (try { $res.stdout | from json } catch { null })
    if not ($parsed | describe | str starts-with "record") {
        print -e $"($CALLER): observation list stdout is not the record"
        exit 1
    }
    $parsed | get -o observations | default []
}

def main [--smoke]: nothing -> nothing {
    let own_run = ($env.FABRO_RUN_ID? | default '')
    if ($own_run | is-empty) {
        print -e $"($CALLER): FABRO_RUN_ID is not bound — the stage reads its own lap's notes"
        exit 1
    }
    let raw = (cat | str join | str trim)
    if ($raw | is-empty) {
        print -e $"($CALLER): stdin carried no adjudication record — the engine's stdin_source must feed output.adjudication"
        exit 1
    }
    let record = (try { $raw | from json } catch { null })
    if not ($record | describe | str starts-with "record") {
        print -e $"($CALLER): stdin is not the adjudication record: ($raw | str substring 0..120)"
        exit 1
    }
    let settled = (settled-ids (read-own-notes $own_run))
    let packets = ($record | get -o packets | default [])
    let remaining = ($packets | where {|p| (($p | get -o run_id | default '') not-in $settled)})
    if ($remaining | is-empty) {
        # The batch is fully settled: route onward, re-serve nothing —
        # no reader of an empty list.
        let label = (if (($record | get -o remaining_in_queue | default 0) > 0) {
            "Batch done, queue not empty"
        } else {
            "Queue settled"
        })
        {preferred_next_label: $label} | to json --raw | print
        return
    }
    let updated = ($record | reject packets | insert packets $remaining)
    emit-envelope 'Settled, next' 'adjudication' $updated $smoke
}
