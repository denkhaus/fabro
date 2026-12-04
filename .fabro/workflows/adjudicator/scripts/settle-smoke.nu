#!/usr/bin/env nu
# Smoke test for the adjudicator settle stage (work#1906): drives
# settle.nu end to end through the channel shim — the stage reads the
# fast path's adjudication record on stdin (the engine's
# stdin_source="context.output.adjudication") and its own lap's
# observation notes through the door, drops every packet whose run a
# `verdict:` or `parked-fork:` note settled THIS lap, and re-serves the
# filtered record (or routes onward when nothing remains). The routing
# labels stay the graph's contract byte-for-byte. No live server: the
# shim fakes every door.
#
# The note shapes that settle (the adjudicate prompt's observation
# duty): `verdict: <run> <field>=<value> because ...` and
# `parked-fork: <run-id> <question ...>`. The settled run is the note's
# first ULID-shaped token (26 chars, Crockford base32 — no I/L/O/U).
# Every other note settles nothing (fail-open per note: the reconcile
# stage stays the truth record).

const SCRIPTS_DIR = (path self | path dirname)

use ../../../scripts/lib/smoke_harness.nu [
    start-fail-log, fail, end-fail-gate, write-shim-state, drive,
    drive-envelope, refuses-missing-server
]
load-env {SMOKE_FAIL_LOG: (start-fail-log 'adjudicator-settle-smoke')}

# The settle stage's OWN run (FABRO_RUN_ID). Only NOTE-embedded ids
# must be ULID-shaped — the regex never sees this one.
const SETTLE_RUN = "01ADJUDICATOR00000000000000A"

# The packet runs (ULID-shaped: no I/L/O/U).
const RUN_A = "01PCKTRNAAAA00000000000001"
const RUN_B = "01PCKTRNBBBB00000000000002"
const RUN_C = "01PCKTRNCCCC00000000000003"
const RUN_D = "01PCKTRNDDDD00000000000005"
const RUN_STRAY = "01STRAYRNDDDD0000000000004"

let state = (mktemp -t adjudicator-settle.XXXXXX.json)
write-shim-state $state {
    items: [], claims: [], nextKey: 9401, log: [],
    runs: [{runId: $SETTLE_RUN, workflowSlug: "adjudicator", status: "running"}],
    observations: [
        {runId: $SETTLE_RUN, seq: 1, category: "note", text: $"verdict: ($RUN_A) merge=enabled because the facts support the claim"}
        {runId: $SETTLE_RUN, seq: 2, category: "note", text: $"parked-fork: ($RUN_B) the scope call is the operator's: republish or archive?"}
        {runId: $SETTLE_RUN, seq: 3, category: "note", text: $"note: the stray run ($RUN_STRAY) was mentioned in passing"}
        {runId: $SETTLE_RUN, seq: 4, category: "note", text: $"verdict: ($RUN_STRAY) merge=refused because not a packet run this lap"}
    ],
}

def packet [run: string]: nothing -> any {
    {run_id: $run, work_item: null, painpoints: [], routed_notes: [], radius_items: 0, has_pull_request: false}
}

# --- Arm 0: the missing-server refusal stays loud (the fact failure
# discipline's outermost half).
refuses-missing-server ($SCRIPTS_DIR | path join "settle.nu") $state [] $"{}\n"

# --- Arm 1: a missing FABRO_RUN_ID fails the stage — the stage reads
# its own lap's notes, so the engine must bind the stage identity.
let no_run = (drive ($SCRIPTS_DIR | path join "settle.nu") $state [] '' $"{}\n")
if $no_run.exit_code == 0 {
    fail "the settle stage must fail loudly without FABRO_RUN_ID — it reads its own lap's notes"
}

# --- Arm 2: the mixed lap — A settled by its verdict note, B by its
# parked-fork note, C and D unsettled. The filter re-serves [C, D] in
# the feed's order and carries the record's other fields through.
let stdin_mixed = ({packets: [(packet $RUN_A), (packet $RUN_B), (packet $RUN_C), (packet $RUN_D)], batch_size: 25, remaining_in_queue: 4} | to json --raw)
let mixed = (drive-envelope ($SCRIPTS_DIR | path join "settle.nu") $state [] $SETTLE_RUN $"($stdin_mixed)\n")
if $mixed.exit_code != 0 {
    fail $"the settle stage must exit green over the mixed lap: ($mixed.stderr | str substring 0..300)"
}
if $mixed.envelope == null {
    fail $"the settle stage must print its routing envelope JSON: ($mixed.stderr | str substring 0..300)"
}
if ($mixed.envelope | get -o preferred_next_label) != "Settled, next" {
    fail $"an unsettled remainder must route back to the agent pass: ($mixed.envelope | get -o preferred_next_label)"
}
let served = ($mixed.envelope | get -o context_updates | default {} | get -o "output.adjudication" | default null)
if $served == null {
    fail "the settled-next route must re-serve the filtered adjudication record"
}
let served_runs = ($served | get -o packets | default [] | each {|p| $p.run_id})
if $served_runs != [$RUN_C, $RUN_D] {
    fail $"the settled packets must drop and the remainder keep the feed's order: ($served_runs | to json -r)"
}
if ($served | get -o remaining_in_queue) != 4 {
    fail $"the re-served record must carry the queue counters through: ($served | to json -r | str substring 0..300)"
}

# --- Arm 3: every packet settled AND the queue drained — the stage
# routes onward and re-serves NOTHING (no reader of an empty list).
let stdin_drained = ({packets: [(packet $RUN_A), (packet $RUN_B)], batch_size: 25, remaining_in_queue: 0} | to json --raw)
let drained = (drive-envelope ($SCRIPTS_DIR | path join "settle.nu") $state [] $SETTLE_RUN $"($stdin_drained)\n")
if $drained.exit_code != 0 {
    fail $"the settle stage must exit green over a drained batch: ($drained.stderr | str substring 0..300)"
}
if ($drained.envelope | get -o preferred_next_label) != "Queue settled" {
    fail $"a fully settled drained batch must route to the reconcile byte-for-byte: ($drained.envelope | get -o preferred_next_label)"
}
if (($drained.envelope | get -o context_updates | default {}) != {}) {
    fail $"the onward route must re-serve no adjudication record: ($drained.envelope | to json -r | str substring 0..300)"
}

# --- Arm 4: every packet settled AND the queue keeps runs — the batch
# end, also onward without a re-serve.
let stdin_batch = ({packets: [(packet $RUN_A), (packet $RUN_B)], batch_size: 25, remaining_in_queue: 5} | to json --raw)
let batch = (drive-envelope ($SCRIPTS_DIR | path join "settle.nu") $state [] $SETTLE_RUN $"($stdin_batch)\n")
if ($batch.exit_code != 0) {
    fail $"the settle stage must exit green over a settled batch end: ($batch.stderr | str substring 0..300)"
}
if ($batch.envelope | get -o preferred_next_label) != "Batch done, queue not empty" {
    fail $"a settled batch with queue remainder must route the batch-end label byte-for-byte: ($batch.envelope | get -o preferred_next_label)"
}

# --- Arm 5: nothing qualifying — the non-note head and the non-packet
# verdict settle nothing, every packet re-serves.
let no_state = (mktemp -t adjudicator-settle-none.XXXXXX.json)
write-shim-state $no_state {
    items: [], claims: [], nextKey: 9402, log: [],
    runs: [{runId: $SETTLE_RUN, workflowSlug: "adjudicator", status: "running"}],
    observations: [
        {runId: $SETTLE_RUN, seq: 1, category: "note", text: $"note: the stray run ($RUN_STRAY) was mentioned in passing"}
        {runId: $SETTLE_RUN, seq: 2, category: "note", text: $"verdict: ($RUN_STRAY) merge=refused because not a packet run this lap"}
    ],
}
let stdin_none = ({packets: [(packet $RUN_A), (packet $RUN_C)], batch_size: 25, remaining_in_queue: 7} | to json --raw)
let none = (drive-envelope ($SCRIPTS_DIR | path join "settle.nu") $no_state [] $SETTLE_RUN $"($stdin_none)\n")
if $none.exit_code != 0 {
    fail $"the settle stage must exit green when nothing settles: ($none.stderr | str substring 0..300)"
}
if ($none.envelope | get -o preferred_next_label) != "Settled, next" {
    fail $"unqualified notes must settle nothing — the lap continues: ($none.envelope | get -o preferred_next_label)"
}
let none_runs = ($none.envelope | get -o context_updates | default {} | get -o "output.adjudication" | default {} | get -o packets | default [] | each {|p| $p.run_id})
if $none_runs != [$RUN_A, $RUN_C] {
    fail $"with no qualifying note every packet must re-serve: ($none_runs | to json -r)"
}

end-fail-gate
