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
# The stale-park sweep (work#1953): the pre-settle-era parks are
# ORPHANED — a parked run outside the iteration set (the work#1523 gate
# excluded it, or its frozen question predates the machinery) never
# re-enters, so no lap ever settles it and it blocks its own deletion
# (ADR-0057: parks are never deletable, force ignored). The fast path
# now rides every parked entry the queue holds on the record's
# `parked_sweep` surface; THIS stage sweeps it with a context-dependent
# decision per run, LLM-free (no manual disposition):
#
#   1. The claimed item OPEN      -> untouched (the question may be live).
#   2. The claimed item CLOSED    -> the run settles: merge=refused (the
#      automatic unpark/unblock — the refusal frees the queue and the
#      work reconciler releases the claim; the item's close disposition
#      IS the answer), and by the park's shape:
#        - the ALREADY-LANDED shape (the park was the already-landed
#          verdict — the planner's `already landed:` note, the run
#          produced nothing): the run's untriaged records settle no_filing
#          along (derived reviewed) so the run is DELETABLE immediately —
#          no triage detour for a run whose whole meaning was "this was
#          already done".
#        - the real-question shape: the records may carry meaning — they
#          ride the triager as today, untouched.
#   3. No claimed item -> no signal, untouched.
#
# The sweep is idempotent per lap: each settlement records its
# `verdict:` rationale note LAST (after the mark and the record
# decisions — a retry before the note re-sweeps, and every door write
# is an upsert), and the note is the same lap-dedupe head the packet
# filter reads.
#
# Routing (GRAPH CONTRACT, byte-for-byte): "Settled, next" re-serves
# the filtered record to the agent pass; "Queue settled" and "Batch
# done, queue not empty" route onward when the filter emptied the
# batch, re-serving nothing (no reader of an empty list); "Queue
# empty" routes the sweep-only lap (the fast path sent a parked-only
# queue — zero packets; the closing pass continues, the reconcile has
# no packets note to read).
# Fact-failure discipline: a failed door read or a missing stdin record
# fails the stage (exit 1, the engine retries); a note without a
# parseable run id settles nothing (fail-open per note).

use ../../../scripts/lib/work_channel.nu [
    server, cli, observation-list-argv, observation-record-argv,
    observation-feed-argv, observation-manage-argv, run-mark-argv,
    work-show-argv, emit-envelope
]

const CALLER = 'adjudicator-settle'

# ULID-shaped token: 26 chars, Crockford base32 (no I/L/O/U).
const ULID_RE = '^[0-9A-HJKMNP-TV-Z]{26}$'

# The note heads that settle a packet (the adjudicate prompt's
# observation duty — every mark or park response records one). The
# sweep's settlement notes ride the `verdict:` head: the same lap-dedupe
# surface, no second registry.
const SETTLING_HEADS = ['verdict:' 'parked-fork:']

# The settle disposition's no_filing reason (work#1953): one wording,
# plain concatenation (the note names item keys and per-criterion
# prose — never an interpolated string over unreviewed text).
def no-filing-reason [work_item: string]: nothing -> string {
    ('the park was the already-landed verdict and item ' + $work_item + ' closed — the run produced nothing; the settle disposition (work#1953)')
}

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

# One parked entry's claimed item state through the read door
# (work#1953): 'open' or 'closed'. Null when the entry carries no item
# (or no project) — no signal, the sweep leaves the park alone. HARD on
# transport failure; an item record that does not resolve fails the
# sweep too (the claim names it — a fact failure, never a silent skip).
def read-item-state [project: any, work_item: any]: nothing -> any {
    if ($work_item | is-empty) or ($project | is-empty) { return null }
    let srv = (server $CALLER)
    let res = (cli $CALLER (work-show-argv $srv $project $work_item))
    if $res.exit_code != 0 {
        print -e $"($CALLER): work show failed for ($work_item): ($res.stderr | str trim | str substring 0..240)"
        exit 1
    }
    let parsed = (try { $res.stdout | from json } catch { null })
    if not ($parsed | describe | str starts-with "record") {
        print -e $"($CALLER): work show stdout is not the item record for ($work_item)"
        exit 1
    }
    $parsed | get -o state | default null
}

# One parked run's untriaged records through the feed door (the
# already-landed shape's record list, work#1953). HARD: a failed read
# fails the stage.
def read-untriaged [run_id: string]: nothing -> list<any> {
    let srv = (server $CALLER)
    let res = (cli $CALLER (observation-feed-argv $srv --run-id $run_id --triage 'untriaged' --sort-by 'recorded' --limit 100 --page 1))
    if $res.exit_code != 0 {
        print -e $"($CALLER): observation feed read failed for ($run_id): ($res.stderr | str trim | str substring 0..240)"
        exit 1
    }
    let parsed = (try { $res.stdout | from json } catch { null })
    if not ($parsed | describe | str starts-with "record") {
        print -e $"($CALLER): observation feed stdout is not the GlobalObservationList record"
        exit 1
    }
    $parsed | get -o observations | default []
}

# One record's no_filing decision through the manage door (work#1953).
# HARD: a failed decision fails the stage (the idempotent retry
# re-writes it; the door upserts).
def settle-record [run_id: string, seq: int, reason: string]: nothing -> nothing {
    let srv = (server $CALLER)
    let res = (cli $CALLER (observation-manage-argv $srv $run_id $seq 'no-filing' $reason))
    if $res.exit_code != 0 {
        print -e $"($CALLER): observation manage failed for ($run_id) seq ($seq): ($res.stderr | str trim | str substring 0..240)"
        exit 1
    }
}

# The stale-park sweep (work#1953): every parked entry the record's
# sweep surface names, with the context-dependent decision per run (see
# the header). Returns the swept run ids — the packet filter drops
# them beside the lap's notes. Idempotent per lap: the verdict note
# each settlement records is the dedupe (a run in `settled` never
# re-sweeps), and it lands LAST — a retry before the note re-sweeps
# over door writes that all upsert.
def sweep-parks [parked_sweep: list<any>, settled: list<string>]: nothing -> list<string> {
    mut swept = []
    for entry in $parked_sweep {
        let run_id = ($entry | get -o run_id | default '')
        let work_item = ($entry | get -o work_item | default null)
        if ($run_id | is-empty) or ($run_id in $settled) or ($run_id in $swept) { continue }
        let state = (read-item-state ($entry | get -o project | default null) $work_item)
        if $state != 'closed' { continue }
        let srv = (server $CALLER)
        # The automatic unpark/unblock: the refused verdict settles the
        # run (it leaves the merge queue) and releases the claim (the
        # reconciler's refused arm) — the item's close disposition IS
        # the answer, no manual disposition.
        let mark = (cli $CALLER (run-mark-argv $srv $run_id 'merge' 'refused'))
        if $mark.exit_code != 0 {
            print -e $"($CALLER): run mark failed for ($run_id) \(refused\): ($mark.stderr | str trim | str substring 0..240)"
            exit 1
        }
        # The shape arm: the already-landed park's records settle
        # no_filing along (the run produced nothing — deletable
        # immediately); the real-question park's records ride the
        # triager untouched.
        mut settled_records = 0
        let landed = ($entry | get -o already_landed | default false)
        if $landed {
            let reason = (no-filing-reason $work_item)
            for record in (read-untriaged $run_id) {
                settle-record $run_id ($record.seq | into int) $reason
                $settled_records = ($settled_records + 1)
            }
        }
        # The settlement note — the lap dedupe AND the operator's
        # record — recorded LAST (retry-safe, see the header). Plain
        # concatenation: the note carries item keys and prose tails.
        let why = (if $landed {
            ('the claimed item ' + $work_item + ' is closed and the park was the already-landed verdict — merge=refused; ' + ($settled_records | into string) + ' record(s) settled no_filing, the run is deletable (work#1953)')
        } else {
            ('the claimed item ' + $work_item + ' is closed — merge=refused; the records ride the triager (work#1953)')
        })
        let note = ('verdict: ' + $run_id + ' merge=refused — ' + $why)
        let res = (cli $CALLER (observation-record-argv $srv 'note' $note))
        if $res.exit_code != 0 {
            print -e $"($CALLER): settlement note failed for ($run_id): ($res.stderr | str trim | str substring 0..240)"
            exit 1
        }
        print ($CALLER + ': swept park ' + $run_id + ' — item ' + $work_item + ' closed')
        $swept = ($swept | append $run_id)
    }
    $swept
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
    # The stale-park sweep first (work#1953): its settlements drop
    # packets beside the lap's own notes.
    let swept = (sweep-parks ($record | get -o parked_sweep | default []) $settled)
    let packets = ($record | get -o packets | default [])
    let had_packets = (not ($packets | is-empty))
    let drop = ($settled | append $swept)
    let remaining = ($packets | where {|p| (($p | get -o run_id | default '') not-in $drop)})
    if ($remaining | is-empty) {
        # The batch is fully settled: route onward, re-serve nothing —
        # no reader of an empty list. The sweep-only lap (the fast path
        # routed a parked-only queue here, zero packets at entry) routes
        # "Queue empty": the closing pass continues, and the reconcile —
        # whose worklist is the packets note the fast path records only
        # when packets exist — has nothing to read.
        let label = (if not $had_packets {
            "Queue empty"
        } else if (($record | get -o remaining_in_queue | default 0) > 0) {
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
