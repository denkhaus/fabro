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
#
# work#2165 adds the fresh-verdict filter: the notes fail open, so the
# stage ALSO re-reads the merge queue through the door and drops every
# packet whose run a mark already settled — the deterministic within-lap
# skip that ends the eleven-fold re-verdict (and the refused flip-flop
# on the already-closed item) the 2026-12-12 lap produced.

const SCRIPTS_DIR = (path self | path dirname)

use ../../../scripts/lib/smoke_harness.nu [
    start-fail-log, fail, end-fail-gate, write-shim-state, drive,
    drive-envelope, refuses-missing-server, shim-env, SHIM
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
    runs: [
        {runId: $SETTLE_RUN, workflowSlug: "adjudicator", status: "running"}
        # The packet runs exist as terminal develop runs (the fresh
        # verdict filter, work#2165, reads the merge queue: a packet
        # whose run does not list drops — these carry no marks, so all
        # four list and the note filter stays the dropper here).
        {runId: $RUN_A, workflowSlug: "develop", status: "succeeded"}
        {runId: $RUN_B, workflowSlug: "develop", status: "succeeded"}
        {runId: $RUN_C, workflowSlug: "develop", status: "succeeded"}
        {runId: $RUN_D, workflowSlug: "develop", status: "succeeded"}
    ],
    observations: [
        {runId: $SETTLE_RUN, seq: 1, category: "note", text: $"verdict: ($RUN_A) merge=enabled because the facts support the claim"}
        {runId: $SETTLE_RUN, seq: 2, category: "note", text: $"parked-fork: ($RUN_B) the scope call is the operator's: republish or archive?"}
        {runId: $SETTLE_RUN, seq: 3, category: "note", text: $"note: the stray run ($RUN_STRAY) was mentioned in passing"}
        {runId: $SETTLE_RUN, seq: 4, category: "note", text: $"verdict: ($RUN_STRAY) merge=refused because not a packet run this lap"}
    ],
}

def packet [run: string]: nothing -> any {
    {run_id: $run, work_item: null, painpoints: [], routed_notes: [], radius_items: 0, has_pull_request: false, comments: null}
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
    runs: [
        {runId: $SETTLE_RUN, workflowSlug: "adjudicator", status: "running"}
        {runId: $RUN_A, workflowSlug: "develop", status: "succeeded"}
        {runId: $RUN_C, workflowSlug: "develop", status: "succeeded"}
    ],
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

# --- work#2176: the dispose stage's operator disposition drops its
# packet for THIS lap. A proposal that failed its structural or
# consistency validation recorded `dispose-refused: <run> — <rule> ...`
# on the lap — the head joined the settling set, so the filter drops
# the packet with NO mark: the packet never re-serves this lap (NO
# retry loop), and the run re-enters as a packet next lap where the
# failure note rides its context. The refused run still lists on the
# fresh queue read (nothing settled), so the note IS the dropper.
const RUN_DISPO = "01PCKTRNGGGG00000000000006"
let dispo_state = (mktemp -t adjudicator-settle-dispo.XXXXXX.json)
write-shim-state $dispo_state {
    items: [], claims: [], nextKey: 9405, log: [],
    runs: [
        {runId: $SETTLE_RUN, workflowSlug: "adjudicator", status: "running"}
        {runId: $RUN_DISPO, workflowSlug: "develop", status: "succeeded"}
        {runId: $RUN_C, workflowSlug: "develop", status: "succeeded"}
    ],
    observations: [
        {runId: $SETTLE_RUN, seq: 1, category: "note", text: ('dispose-refused: ' + $RUN_DISPO + ' — criteria-cited: the proposal cites no criteria (proposed enabled)')}
    ],
}
let stdin_dispo = ({packets: [(packet $RUN_DISPO), (packet $RUN_C)], batch_size: 25, remaining_in_queue: 2} | to json --raw)
let dispo = (drive-envelope ($SCRIPTS_DIR | path join "settle.nu") $dispo_state [] $SETTLE_RUN $"($stdin_dispo)\n")
if $dispo.exit_code != 0 {
    fail $"the dispose-disposition lap must exit green: ($dispo.stderr | str substring 0..300)"
}
if ($dispo.envelope | get -o preferred_next_label) != "Settled, next" {
    fail $"the dispose-disposition lap keeps serving the untouched packets: ($dispo.envelope | get -o preferred_next_label)"
}
let dispo_served = ($dispo.envelope | get -o context_updates | default {} | get -o "output.adjudication" | default {} | get -o packets | default [] | each {|p| $p.run_id})
if $dispo_served != [$RUN_C] {
    fail $"the dispositioned packet must drop WITHOUT a mark, the untouched packet re-serves: ($dispo_served | to json -r)"
}
if (((open --raw $dispo_state | from json) | get -o marks | default []) | is-not-empty) {
    fail "the dispose disposition writes no verdict — NO mark rides a failed validation (work#2176)"
}

# --- work#2165: the fresh-verdict filter (the deterministic within-lap
# skip). The live lap of 2026-12-12 re-verdicted one run ELEVEN times —# the note filter fails open per drifted note, and the agent even
# NOTICED the settle ("already settled by an earlier firing") and
# continued anyway. The queue door is the truth: a run the pass settled
# leaves the merge queue the moment its mark lands, so its packet drops
# WITHOUT any note; a parked run still lists (parked is not settled) and
# re-serves; an untouched run keeps serving. The flip-flop shape (a
# wrong verdict on a settled run whose item already closed) dies here:
# the settled packet is never served again.
const RUN_SETTLED_MARK = "01PCKTRNEEEE00000000000004"
const RUN_PARKED_MARK = "01PCKTRNFFFF00000000000005"
let fresh_state = (mktemp -t adjudicator-settle-fresh.XXXXXX.json)
write-shim-state $fresh_state {
    items: [], claims: [], nextKey: 9403, log: [],
    runs: [
        {runId: $SETTLE_RUN, workflowSlug: "adjudicator", status: "running"}
        {runId: $RUN_SETTLED_MARK, workflowSlug: "develop", status: "succeeded"}
        {runId: $RUN_PARKED_MARK, workflowSlug: "develop", status: "succeeded"}
        {runId: $RUN_C, workflowSlug: "develop", status: "succeeded"}
    ],
    marks: [
        # The agent's settle — the mark IS the settle, no note recorded
        # (the drifted-note shape: the old filter saw nothing here).
        {runId: $RUN_SETTLED_MARK, field: "merge", verdict: "verified", byRun: $SETTLE_RUN}
        # A parked re-park: still queued, the note filter's class.
        {runId: $RUN_PARKED_MARK, field: "merge", verdict: "parked", byRun: $SETTLE_RUN}
    ],
    observations: [
        # The drift: prose mentioning the settled run settles nothing.
        {runId: $SETTLE_RUN, seq: 1, category: "note", text: $"note: the settled run ($RUN_SETTLED_MARK) needs no re-mark — yet the old filter kept serving it"}
    ],
}
let stdin_fresh = ({packets: [(packet $RUN_SETTLED_MARK), (packet $RUN_PARKED_MARK), (packet $RUN_C)], batch_size: 25, remaining_in_queue: 3} | to json --raw)
let fresh = (drive-envelope ($SCRIPTS_DIR | path join "settle.nu") $fresh_state [] $SETTLE_RUN $"($stdin_fresh)\n")
if $fresh.exit_code != 0 {
    fail $"the fresh-verdict lap must exit green: ($fresh.stderr | str substring 0..300)"
}
if ($fresh.envelope | get -o preferred_next_label) != "Settled, next" {
    fail $"the fresh-verdict lap keeps serving the unsettled packets: ($fresh.envelope | get -o preferred_next_label)"
}
let fresh_served = ($fresh.envelope | get -o context_updates | default {} | get -o "output.adjudication" | default {} | get -o packets | default [] | each {|p| $p.run_id})
if $fresh_served != [$RUN_PARKED_MARK, $RUN_C] {
    fail $"the settled run's packet must drop WITHOUT a note \(the queue read is the deterministic skip\), the parked and untouched packets re-serve: ($fresh_served | to json -r)"
}
# The drop rode the queue door: exactly one PLAIN fresh merge-queue
# read for the filter (field=merge, workflow=develop, no verdict — the
# batch's own scope). work#2212's drain arm adds the three
# verdict-filtered reads beside it; the pin below keeps them apart on
# the empty verdict flag.
let fresh_queue_log = ((open --raw $fresh_state | from json | get -o log | default []) | where {|l|
    (($l.argv | get -o 0 | default '') == 'run') and (($l.argv | get -o 1 | default '') == 'queue') and (($l.flags?.field? | default '') == 'merge') and (($l.flags?.workflow? | default '') == 'develop') and (($l.flags?.verdict? | default '') == '')
})
if ($fresh_queue_log | length) != 1 {
    fail $"the fresh-verdict filter reads the merge queue once: ($fresh_queue_log | to json -r)"
}

# --- work#1953: the stale-park sweep ---------------------------------------
# The three fixture shapes: an OPEN-item park (untouched — the question
# may be live) and two CLOSED-item parks (merge=refused + run-resolve —
# the item's close disposition IS the answer; the records ride the
# triager untouched, work#2171: the no_filing triage arm retired with
# the observation_triage grant).
const PARK_OPEN = "01PARKPEN00000000000000000"
const PARK_LANDED = "01PARKD0NE0000000000000000"
const PARK_QUESTION = "01PARKASK00000000000000000"

# The sweep fixture state: the three items, the two parked runs' records
# (untouched by the sweep — the triager owns every disposition), no
# prior settle notes.
let sweep_state = (mktemp -t adjudicator-settle-sweep.XXXXXX.json)
write-shim-state $sweep_state {
    items: [
        {itemKey: "denkhaus/work#10", title: "The open fork", body: "the item body", state: "open", labels: []}
        {itemKey: "denkhaus/work#11", title: "The closed already-landed item", body: "the item body", state: "closed", labels: []}
        {itemKey: "denkhaus/work#12", title: "The closed real-question item", body: "the item body", state: "closed", labels: []}
    ],
    claims: [], nextKey: 9410, log: [],
    runs: [
        {runId: $SETTLE_RUN, workflowSlug: "adjudicator", status: "running"}
        # The packet run the arms 6/9 laps keep serving (work#2165: it
        # must list on the fresh merge-queue read).
        {runId: $RUN_C, workflowSlug: "develop", status: "succeeded"}
    ],
    observations: [
        {runId: $PARK_LANDED, seq: 1, category: "note", text: "already landed: denkhaus/work#11 — fix in 0a07bacd9; per criterion: c1 PASS; residual: none"}
        {runId: $PARK_LANDED, seq: 2, category: "painpoint", text: "fact=patch-visibility verdict=not-visible base=abc1234"}
        {runId: $PARK_QUESTION, seq: 1, category: "note", text: "parked-fork: should the frozen question's findings file as unfinished or exempt?"}
    ],
}

# work#2171: the sweep entry carries the claim's item and project — the
# already-landed shape signal left the surface with the triage arm it fed.
def sweep-entry [run: string, item: string]: nothing -> any {
    {run_id: $run, work_item: $item, project: "fabro"}
}

# --- Arm 6 (the mixed lap): the open-item park is untouched, both
# closed-item parks refuse + resolve (the already-landed shape and the
# real-question shape now share one disposition), every swept park's
# records stay untouched (the triager owns them), and a swept packet
# drops from the re-served list.
let stdin_sweep = ({packets: [(packet $PARK_QUESTION), (packet $RUN_C)], parked_sweep: [
    (sweep-entry $PARK_OPEN "denkhaus/work#10")
    (sweep-entry $PARK_LANDED "denkhaus/work#11")
    (sweep-entry $PARK_QUESTION "denkhaus/work#12")
], batch_size: 25, remaining_in_queue: 0} | to json --raw)
let swept = (drive-envelope ($SCRIPTS_DIR | path join "settle.nu") $sweep_state [] $SETTLE_RUN $"($stdin_sweep)\n")
if $swept.exit_code != 0 {
    fail $"the sweep lap must exit green: ($swept.stderr | str substring 0..300)"
}
if ($swept.envelope | get -o preferred_next_label) != "Settled, next" {
    fail $"the sweep lap keeps serving the unsettled packet: ($swept.envelope | get -o preferred_next_label)"
}
let sweep_state_after = (open --raw $sweep_state | from json)
let sweep_marks = ($sweep_state_after | get -o marks | default [])
let refused_ids = ($sweep_marks | where {|m| $m.field == "merge" and $m.verdict == "refused"} | get runId | sort)
if $refused_ids != [$PARK_QUESTION, $PARK_LANDED] {
    fail $"the closed-item parks refuse, the open-item park never marks: ($sweep_marks | to json -r)"
}
# work#2171: no manage call may exist — the observation_triage grant
# left the workflow with the no_filing arm, so ANY manage attempt from
# this stage would be a grantless door refusal.
let manage_log = ($sweep_state_after | get -o log | default [] | where {|l|
    (($l.argv | get -o 0 | default '') == 'observation') and (($l.argv | get -o 1 | default '') == 'manage')
})
if ($manage_log | is-not-empty) {
    fail $"the sweep must leave every record disposition to the triager — no manage call \(work#2171\): ($manage_log | to json -r)"
}
let landed_records = ($sweep_state_after | get -o observations | default [] | where {|o| $o.runId == $PARK_LANDED})
if (($landed_records | where {|o| ($o | get -o triage | default 'untriaged') != 'untriaged'} | length) != 0) {
    fail $"the swept park's records stay untouched — the triager owns every disposition \(work#2171\): ($landed_records | to json -r)"
}
# The settlement note: one verdict-rationale note per swept park, on the
# settle run (the lap dedupe AND the operator's record).
let settle_notes = ($sweep_state_after | get -o observations | default [] | where {|o| $o.runId == $SETTLE_RUN and $o.category == "note"})
for run in [$PARK_LANDED, $PARK_QUESTION] {
    let hits = ($settle_notes | where {|o| ($o.text | str starts-with $"verdict: ($run) merge=refused — ")})
    if ($hits | length) != 1 {
        fail $"each swept park records exactly one settlement note: ($settle_notes | to json -r)"
    }
}
# The swept packet (the real-question park, also served as a packet)
# drops from the re-served list; the ordinary packet keeps serving.
let swept_served = ($swept.envelope | get -o context_updates | default {} | get -o "output.adjudication" | default null)
if $swept_served == null {
    fail "the sweep lap re-serves the filtered adjudication record"
}
let swept_served_runs = ($swept_served | get -o packets | default [] | each {|p| $p.run_id})
if $swept_served_runs != [$RUN_C] {
    fail $"the swept park's packet must drop, the ordinary packet keeps serving: ($swept_served_runs | to json -r)"
}

# --- Arm 7 (the sweep-only lap): the fast path routed a parked-only
# queue here — zero packets. The sweep settles, the stage routes "Queue
# empty" (the closing pass onward; the reconcile has no packets note to
# read).
let only_state = (mktemp -t adjudicator-settle-only.XXXXXX.json)
write-shim-state $only_state {
    items: [
        {itemKey: "denkhaus/work#11", title: "The closed already-landed item", body: "the item body", state: "closed", labels: []}
    ],
    claims: [], nextKey: 9411, log: [],
    runs: [{runId: $SETTLE_RUN, workflowSlug: "adjudicator", status: "running"}],
    observations: [
        {runId: $PARK_LANDED, seq: 1, category: "painpoint", text: "fact=patch-visibility verdict=not-visible base=abc1234"}
    ],
}
let stdin_only = ({packets: [], parked_sweep: [(sweep-entry $PARK_LANDED "denkhaus/work#11")], batch_size: 25, remaining_in_queue: 0} | to json --raw)
let only = (drive-envelope ($SCRIPTS_DIR | path join "settle.nu") $only_state [] $SETTLE_RUN $"($stdin_only)\n")
if $only.exit_code != 0 {
    fail $"the sweep-only lap must exit green: ($only.stderr | str substring 0..300)"
}
if ($only.envelope | get -o preferred_next_label) != "Queue empty" {
    fail $"a sweep-only lap routes Queue empty \(the closing pass, never the reconcile\): ($only.envelope | get -o preferred_next_label)"
}
let only_marks = (open --raw $only_state | from json | get -o marks | default [])
if (($only_marks | where {|m| $m.runId == $PARK_LANDED and $m.verdict == "refused"} | length) != 1) {
    fail $"the sweep-only lap still settles the closed-item park: ($only_marks | to json -r)"
}

# --- Arm 8 (the lap dedupe): a park the lap already settled (its
# verdict note from an earlier visit) is never re-swept — no second
# mark, no second door write.
let dedupe_state = (mktemp -t adjudicator-settle-dedupe.XXXXXX.json)
write-shim-state $dedupe_state {
    items: [
        {itemKey: "denkhaus/work#11", title: "The closed already-landed item", body: "the item body", state: "closed", labels: []}
    ],
    claims: [], nextKey: 9412, log: [],
    runs: [{runId: $SETTLE_RUN, workflowSlug: "adjudicator", status: "running"}],
    observations: [
        {runId: $SETTLE_RUN, seq: 1, category: "note", text: $"verdict: ($PARK_LANDED) merge=refused — the claimed item denkhaus/work#11 is closed"}
        {runId: $PARK_LANDED, seq: 1, category: "painpoint", text: "fact=patch-visibility verdict=not-visible base=abc1234"}
    ],
}
let stdin_dedupe = ({packets: [], parked_sweep: [(sweep-entry $PARK_LANDED "denkhaus/work#11")], batch_size: 25, remaining_in_queue: 0} | to json --raw)
let dedupe = (drive-envelope ($SCRIPTS_DIR | path join "settle.nu") $dedupe_state [] $SETTLE_RUN $"($stdin_dedupe)\n")
if $dedupe.exit_code != 0 {
    fail $"the dedupe lap must exit green: ($dedupe.stderr | str substring 0..300)"
}
let dedupe_state_after = (open --raw $dedupe_state | from json)
if ((($dedupe_state_after | get -o marks | default []) | where {|m| $m.runId == $PARK_LANDED}) | length) != 0 {
    fail "a park the lap already settled is never re-marked — the verdict note is the dedupe"
}

# --- Arm 8b (work#2171): the verdict door's settled answer is the
# benign settled-skip. The mark rides mark-run-hard: a refusal carrying
# the typed `verdict_settled` code (the shim's markFail harness, the
# door's bracketed rendering) must NOT fail the stage, NOT retry, and
# NOT record a settlement note — the door's answer is the authority,
# the run drops.
let settled_state = (mktemp -t adjudicator-settle-doorsettled.XXXXXX.json)
write-shim-state $settled_state {
    items: [
        {itemKey: "denkhaus/work#11", title: "The closed item", body: "the item body", state: "closed", labels: []}
    ],
    claims: [], nextKey: 9413, log: [],
    runs: [{runId: $SETTLE_RUN, workflowSlug: "adjudicator", status: "running"}],
    observations: [],
    markFail: {"01PARKD0NE0000000000000000": "verdict_settled"},
}
let stdin_settled = ({packets: [], parked_sweep: [(sweep-entry $PARK_LANDED "denkhaus/work#11")], batch_size: 25, remaining_in_queue: 0} | to json --raw)
let settled = (drive ($SCRIPTS_DIR | path join "settle.nu") $settled_state [] $SETTLE_RUN $"($stdin_settled)\n")
if $settled.exit_code != 0 {
    fail $"the verdict door's settled answer must be the benign settled-skip, never a stage failure \(work#2171\): ($settled.stderr | str substring 0..300)"
}
if not ($settled.stdout | str contains "already settled") {
    fail $"the settled-skip names the door's answer: ($settled.stdout | str substring 0..300)"
}
if not ($settled.stdout | str contains '"Queue empty"') {
    fail $"the settled-skipped lap still routes onward: ($settled.stdout | str substring 0..300)"
}
let settled_state_after = (open --raw $settled_state | from json)
if ((($settled_state_after | get -o marks | default []) | where {|m| $m.runId == $PARK_LANDED}) | length) != 0 {
    fail "a settled-refused mark records no verdict — the door refused the write"
}
if (($settled_state_after | get -o observations | default [] | where {|o| $o.runId == $SETTLE_RUN and $o.category == "note"}) | is-not-empty) {
    fail "a settled-skipped park records no settlement note — the sweep drops it silently"
}

# --- Arm 9 (the item-less park): no claimed item means no signal —
# untouched, never refused.
let itemless = ({packets: [(packet $RUN_C)], parked_sweep: [{run_id: $RUN_D, work_item: null, project: null}], batch_size: 25, remaining_in_queue: 3} | to json --raw)
let itemless_drive = (drive-envelope ($SCRIPTS_DIR | path join "settle.nu") $sweep_state [] $SETTLE_RUN $"($itemless)\n")
if $itemless_drive.exit_code != 0 {
    fail $"the itemless park lap must exit green: ($itemless_drive.stderr | str substring 0..300)"
}
if ($itemless_drive.envelope | get -o preferred_next_label) != "Settled, next" {
    fail $"the itemless park settles nothing — the lap continues: ($itemless_drive.envelope | get -o preferred_next_label)"
}

# --- Arm 10 (the resolve arm, work#2081): the claims-ledger walk that
# reaches the queue-invisible parks. A closed-item park resolves to its
# recorded terminal verdict through the run-resolve door; an OPEN-item
# park is NEVER resolved (the guard: a human still decides, ADR-0057);
# a live closed-item claim is a typed skip, never a write and never a
# stage failure.
let RESOLVE_PARK_GREEN = "01PARKGRN0000000000000000A"
let RESOLVE_PARK_OPEN = "01PARKGRN0000000000000000B"
let RESOLVE_LIVE = "01PARKACT0000000000000000C"
let resolve_state = (mktemp -t adjudicator-settle-resolve.XXXXXX.json)
write-shim-state $resolve_state {
    items: [
        {itemKey: "denkhaus/work#20", title: "The closed park item", body: "the item body", state: "closed", labels: []}
        {itemKey: "denkhaus/work#21", title: "The OPEN park item", body: "the item body", state: "open", labels: []}
        {itemKey: "denkhaus/work#22", title: "The closed live item", body: "the item body", state: "closed", labels: []}
    ],
    claims: [
        {claimId: "claim-20", itemKey: "denkhaus/work#20", runId: $RESOLVE_PARK_GREEN, lane: "loop", state: "active"}
        {claimId: "claim-21", itemKey: "denkhaus/work#21", runId: $RESOLVE_PARK_OPEN, lane: "loop", state: "active"}
        {claimId: "claim-22", itemKey: "denkhaus/work#22", runId: $RESOLVE_LIVE, lane: "loop", state: "active"}
    ],
    nextKey: 9420, log: [],
    runs: [
        {runId: $SETTLE_RUN, workflowSlug: "adjudicator", status: "running"}
        {runId: $RESOLVE_PARK_GREEN, workflowSlug: "develop", status: "blocked(parked)"}
        {runId: $RESOLVE_PARK_OPEN, workflowSlug: "develop", status: "blocked(parked)"}
        {runId: $RESOLVE_LIVE, workflowSlug: "develop", status: "running"}
    ],
    observations: [],
}
let stdin_resolve = ({packets: [], parked_sweep: [], batch_size: 25, remaining_in_queue: 0} | to json --raw)
let resolved = (drive-envelope ($SCRIPTS_DIR | path join "settle.nu") $resolve_state [] $SETTLE_RUN $"($stdin_resolve)\n")
if $resolved.exit_code != 0 {
    fail $"the resolve lap must exit green: ($resolved.stderr | str substring 0..300)"
}
if ($resolved.envelope | get -o preferred_next_label) != "Queue empty" {
    fail $"the resolve arm changes no routing — the empty lap still routes Queue empty: ($resolved.envelope | get -o preferred_next_label)"
}
let resolve_state_after = (open --raw $resolve_state | from json)
let resolve_log = ($resolve_state_after | get -o log | default [] | where {|l|
    (($l.argv | get -o 0 | default '') == 'run') and (($l.argv | get -o 1 | default '') == 'resolve')
})
let resolved_targets = ($resolve_log | each {|l| $l.argv | get -o 2 | default ''})
if ($RESOLVE_PARK_GREEN not-in $resolved_targets) {
    fail $"the closed-item park drives the resolve door: ($resolve_log | to json -r)"
}
if ($RESOLVE_PARK_OPEN in $resolved_targets) {
    fail $"THE GUARD: an open-item park never reaches the resolve door — a human still decides: ($resolve_log | to json -r)"
}
if ($RESOLVE_LIVE not-in $resolved_targets) {
    fail $"a live closed-item claim still drives the door — its typed refusal is the skip: ($resolve_log | to json -r)"
}
let runs_after = ($resolve_state_after | get -o runs | default [])
if (($runs_after | where {|r| $r.runId == $RESOLVE_PARK_GREEN} | get -o 0 | default {} | get -o status | default '') != "succeeded(completed)") {
    fail $"the closed-item park settles to its recorded terminal verdict: ($runs_after | to json -r)"
}
if (($runs_after | where {|r| $r.runId == $RESOLVE_PARK_OPEN} | get -o 0 | default {} | get -o status | default '') != "blocked(parked)") {
    fail $"THE GUARD: the open-item park's status is untouched: ($runs_after | to json -r)"
}
if (($runs_after | where {|r| $r.runId == $RESOLVE_LIVE} | get -o 0 | default {} | get -o status | default '') != "running") {
    fail $"the live run's typed refusal changes nothing: ($runs_after | to json -r)"
}
# One park-resolved note per resolution, on the settle run — the lap
# dedupe and the operator's record.
let resolve_notes = ($resolve_state_after | get -o observations | default [] | where {|o|
    $o.runId == $SETTLE_RUN and $o.category == "note" and ($o.text | str starts-with $"park-resolved: ($RESOLVE_PARK_GREEN)")
})
if ($resolve_notes | length) != 1 {
    fail $"exactly one park-resolved note records the resolution: ($resolve_state_after | get -o observations | default [] | to json -r)"
}

# --- Arm 11 (the resolve dedupe): a park the lap already resolved
# (its park-resolved note) never re-drives the door — the note is the
# lap dedupe; the door itself is idempotent anyway.
let stdin_resolve_again = ({packets: [], parked_sweep: [], batch_size: 25, remaining_in_queue: 0} | to json --raw)
let resolved_again = (drive-envelope ($SCRIPTS_DIR | path join "settle.nu") $resolve_state [] $SETTLE_RUN $"($stdin_resolve_again)\n")
if $resolved_again.exit_code != 0 {
    fail $"the dedupe resolve lap must exit green: ($resolved_again.stderr | str substring 0..300)"
}
let resolve_log_after = (open --raw $resolve_state | from json | get -o log | default [] | where {|l|
    (($l.argv | get -o 0 | default '') == 'run') and (($l.argv | get -o 1 | default '') == 'resolve')
})
if (($resolve_log_after | where {|l| ($l.argv | get -o 2 | default '') == $RESOLVE_PARK_GREEN} | length) != 1) {
    fail $"a park the lap already resolved is never re-driven: ($resolve_log_after | to json -r)"
}

# --- Arm 11b (the orphaned-park drain, work#2212): the verdict-filtered
# merge reads name the parks a SETTLED verdict left behind. The fixture
# shapes: the green orphan (finished park, merge=verified, item closed,
# no claim) resolves through the door once; the OPEN-item park stays
# (THE GUARD, ADR-0057 — the seven hard parks stay); the CLAIMED park
# (item closed) is the claims-ledger arm's to resolve (work#2081 — its
# live claim pins it) and the drain never re-drives it; the terminal
# run (not a park) never reaches the door.
const ORPH_GREEN = "01ORPHGRN0000000000000000A"
const ORPH_OPEN = "01ORPHGRN0000000000000000B"
const ORPH_CLAIM = "01ORPHGRN0000000000000000C"
const ORPH_TERM = "01ORPHTRM0000000000000000D"
let orphan_state = (mktemp -t adjudicator-settle-orphan.XXXXXX.json)
write-shim-state $orphan_state {
    items: [
        {itemKey: "denkhaus/work#30", title: "The closed orphan item", body: "the item body", state: "closed", labels: []}
        {itemKey: "denkhaus/work#31", title: "The OPEN hard-park item", body: "the item body", state: "open", labels: []}
        {itemKey: "denkhaus/work#32", title: "The closed claimed item", body: "the item body", state: "closed", labels: []}
        {itemKey: "denkhaus/work#33", title: "The closed terminal item", body: "the item body", state: "closed", labels: []}
    ],
    claims: [
        {claimId: "claim-32", itemKey: "denkhaus/work#32", runId: $ORPH_CLAIM, lane: "loop", state: "active"}
    ],
    nextKey: 9430, log: [],
    runs: [
        {runId: $SETTLE_RUN, workflowSlug: "adjudicator", status: "running"}
        {runId: $ORPH_GREEN, workflowSlug: "develop", status: "blocked", blockedReason: "parked", claimedItem: "denkhaus/work#30", project: "fabro"}
        {runId: $ORPH_OPEN, workflowSlug: "develop", status: "blocked", blockedReason: "parked", claimedItem: "denkhaus/work#31", project: "fabro"}
        {runId: $ORPH_CLAIM, workflowSlug: "develop", status: "blocked", blockedReason: "parked", claimedItem: "denkhaus/work#32", project: "fabro"}
        {runId: $ORPH_TERM, workflowSlug: "develop", status: "succeeded", claimedItem: "denkhaus/work#33", project: "fabro"}
    ],
    marks: [
        {runId: $ORPH_GREEN, field: "merge", verdict: "verified", byRun: $SETTLE_RUN}
        {runId: $ORPH_OPEN, field: "merge", verdict: "refused", byRun: $SETTLE_RUN}
        {runId: $ORPH_CLAIM, field: "merge", verdict: "verified", byRun: $SETTLE_RUN}
        {runId: $ORPH_TERM, field: "merge", verdict: "refused", byRun: $SETTLE_RUN}
    ],
    observations: [],
}
let stdin_orphan = ({packets: [], parked_sweep: [], batch_size: 25, remaining_in_queue: 0} | to json --raw)
let orphan = (drive-envelope ($SCRIPTS_DIR | path join "settle.nu") $orphan_state [] $SETTLE_RUN $"($stdin_orphan)\n")
if $orphan.exit_code != 0 {
    fail $"the orphan-drain lap must exit green: ($orphan.stderr | str substring 0..300)"
}
if ($orphan.envelope | get -o preferred_next_label) != "Queue empty" {
    fail $"the orphan drain changes no routing — the empty lap still routes Queue empty: ($orphan.envelope | get -o preferred_next_label)"
}
let orphan_state_after = (open --raw $orphan_state | from json)
let orphan_resolve_log = ($orphan_state_after | get -o log | default [] | where {|l|
    (($l.argv | get -o 0 | default '') == 'run') and (($l.argv | get -o 1 | default '') == 'resolve')
})
let orphan_targets = ($orphan_resolve_log | each {|l| $l.argv | get -o 2 | default ''})
# Exactly two calls, one per run: the CLAIMED park resolves through the
# claims-ledger arm (work#2081 — its live claim pins it, the item is
# closed) and the green orphan through the drain — the drain adds NO
# second call for the claimed park (the live-claim guard skips it, the
# dedupe holds).
if ($orphan_targets | length) != 2 {
    fail $"one call per run across both arms \(work#2081 + work#2212\): ($orphan_resolve_log | to json -r)"
}
if (($orphan_targets | where {|t| $t == $ORPH_GREEN} | length) != 1) {
    fail $"the green orphan (settled verdict + no claim + closed item) drives the door exactly once: ($orphan_targets | to json -r)"
}
if (($orphan_targets | where {|t| $t == $ORPH_CLAIM} | length) != 1) {
    fail $"the claimed park resolves once — the claims-ledger arm owns it, the drain never re-drives: ($orphan_targets | to json -r)"
}
if ($ORPH_OPEN in $orphan_targets) or ($ORPH_TERM in $orphan_targets) {
    fail $"THE GUARD: the open-item park and the terminal run never reach the door: ($orphan_targets | to json -r)"
}
let orphan_runs_after = ($orphan_state_after | get -o runs | default [])
if (($orphan_runs_after | where {|r| $r.runId == $ORPH_GREEN} | get -o 0 | default {} | get -o status | default '') != "succeeded(completed)") {
    fail $"the orphan settles to its recorded terminal verdict: ($orphan_runs_after | to json -r)"
}
if (($orphan_runs_after | where {|r| $r.runId == $ORPH_OPEN} | get -o 0 | default {} | get -o status | default '') != "blocked") {
    fail $"THE GUARD: the open-item park's status is untouched — a human still decides \(ADR-0057\): ($orphan_runs_after | to json -r)"
}
if (($orphan_runs_after | where {|r| $r.runId == $ORPH_TERM} | get -o 0 | default {} | get -o status | default '') != "succeeded") {
    fail $"the terminal run is untouched — the drain never calls the door on a non-park: ($orphan_runs_after | to json -r)"
}
# The verdict is already on record: the drain records the
# park-resolved note only — no verdict mark rides the lap (the four
# fixture marks are the population's own).
if (($orphan_state_after | get -o marks | default []) | length) != 4 {
    fail $"the drain writes no verdict — the settled verdict is the record \(work#2212\): ($orphan_state_after | get -o marks | default [] | to json -r)"
}
let orphan_notes = ($orphan_state_after | get -o observations | default [] | where {|o|
    $o.runId == $SETTLE_RUN and $o.category == "note" and ($o.text | str starts-with $"park-resolved: ($ORPH_GREEN)")
})
if ($orphan_notes | length) != 1 {
    fail $"exactly one park-resolved note records the drain: ($orphan_state_after | get -o observations | default [] | to json -r)"
}

# --- Arm 11c (the drain dedupe): a park the lap already drained (its
# park-resolved note) is never re-driven — the note is the lap dedupe;
# the door itself is idempotent anyway.
let orphan_again = (drive-envelope ($SCRIPTS_DIR | path join "settle.nu") $orphan_state [] $SETTLE_RUN $"($stdin_orphan)\n")
if $orphan_again.exit_code != 0 {
    fail $"the dedupe drain lap must exit green: ($orphan_again.stderr | str substring 0..300)"
}
let orphan_resolve_log_after = (open --raw $orphan_state | from json | get -o log | default [] | where {|l|
    (($l.argv | get -o 0 | default '') == 'run') and (($l.argv | get -o 1 | default '') == 'resolve')
})
if (($orphan_resolve_log_after | where {|l| ($l.argv | get -o 2 | default '') == $ORPH_GREEN} | length) != 1) {
    fail $"a park the lap already drained is never re-driven: ($orphan_resolve_log_after | to json -r)"
}

# --- work#2165: the loop's deterministic termination. The failed lap
# of 2026-12-12 died at node 4's firing budget of 30: the agent
# re-adjudicated the same frozen packets for 30 firings because the
# note filter never dropped the settled ones. The loop now ends on the
# CONSUMED packet list: the fresh-verdict filter drops every settled
# packet, and the re-served record carries settle_visit — a full cycle
# that settles nothing routes the onward labels itself. The budget
# stays the safety net, never the exit.
const LOOP_C = "01PCKTRNCCCC00000000000003"
const LOOP_D = "01PCKTRNDDDD00000000000005"
let loop_state = (mktemp -t adjudicator-settle-loop.XXXXXX.json)
write-shim-state $loop_state {
    items: [], claims: [], nextKey: 9404, log: [],
    runs: [
        {runId: $SETTLE_RUN, workflowSlug: "adjudicator", status: "running"}
        {runId: $LOOP_C, workflowSlug: "develop", status: "succeeded"}
        {runId: $LOOP_D, workflowSlug: "develop", status: "succeeded"}
    ],
    observations: [],
}
def loop-stdin [record: any]: nothing -> string {
    $record | to json --raw
}
def loop-served [envelope: any]: nothing -> any {
    $envelope | get -o context_updates | default {} | get -o "output.adjudication" | default null
}

# Arm 12 (the no-progress exit): a full cycle that settles nothing ends
# the loop on the SECOND settle visit — the agent cannot spin to the
# firing budget. N=2 packets, no marks, no notes: visit 1 re-serves,
# visit 2 sees the unchanged count and routes onward.
let stdin_loop = ({packets: [(packet $LOOP_C), (packet $LOOP_D)], batch_size: 25, remaining_in_queue: 0} | to json --raw)
let loop_v1 = (drive-envelope ($SCRIPTS_DIR | path join "settle.nu") $loop_state [] $SETTLE_RUN $"($stdin_loop)\n")
if $loop_v1.exit_code != 0 {
    fail $"loop visit 1 must exit green: ($loop_v1.stderr | str substring 0..300)"
}
if ($loop_v1.envelope | get -o preferred_next_label) != "Settled, next" {
    fail $"loop visit 1 re-serves the fresh batch: ($loop_v1.envelope | get -o preferred_next_label)"
}
let loop_rec1 = (loop-served $loop_v1.envelope)
if $loop_rec1 == null {
    fail "loop visit 1 must re-serve the record"
}
if (($loop_rec1 | get -o settle_visit | default {}) != {visits: 1, remaining: 2}) {
    fail $"the re-served record carries the visit marker: ($loop_rec1 | to json -r | str substring 0..300)"
}
let loop_v2 = (drive-envelope ($SCRIPTS_DIR | path join "settle.nu") $loop_state [] $SETTLE_RUN $"((loop-stdin $loop_rec1))\n")
if $loop_v2.exit_code != 0 {
    fail $"loop visit 2 must exit green: ($loop_v2.stderr | str substring 0..300)"
}
if ($loop_v2.envelope | get -o preferred_next_label) != "Queue settled" {
    fail $"a full cycle that settled nothing must END the loop \(remaining_in_queue=0 → the onward label\), never spin: ($loop_v2.envelope | get -o preferred_next_label)"
}
if (($loop_v2.envelope | get -o context_updates | default {}) != {}) {
    fail $"the no-progress exit re-serves nothing: ($loop_v2.envelope | to json -r | str substring 0..300)"
}

# Arm 13 (the consumption lap): N packets, one consumption each — the
# settle stage sees at most N+1 visits and routes onward on the
# CONSUMED list. The consuming marks ride the shim as verify marks
# between visits (exactly one per packet — the flip-flop shape needs a
# second write on a settled run, and its packet is gone by then).
# work#2176: the writer behind these marks is the dispose stage (the
# agent proposes, dispose marks); the filter's contract is unchanged.
let agent_mark_loop = {|run: string| do {
    with-env (shim-env $SHIM $loop_state) {
        with-env {FABRO_RUN_ID: $SETTLE_RUN} {
            ^nu $SHIM run mark $run merge=verified --server "http://127.0.0.1:1"
        }
    }
} | complete }
let m1 = (do $agent_mark_loop $LOOP_C)
if $m1.exit_code != 0 {
    fail $"the loop lap's first agent firing must mark: ($m1.stderr | str substring 0..200)"
}
let loop_c1 = (drive-envelope ($SCRIPTS_DIR | path join "settle.nu") $loop_state [] $SETTLE_RUN $"((loop-stdin $loop_rec1))\n")
if ($loop_c1.envelope | get -o preferred_next_label) != "Settled, next" {
    fail $"one packet settled, one remains — the loop continues: ($loop_c1.envelope | get -o preferred_next_label)"
}
let loop_rec2 = (loop-served $loop_c1.envelope)
let loop_served2 = ($loop_rec2 | get -o packets | default [] | each {|p| $p.run_id})
if $loop_served2 != [$LOOP_D] {
    fail $"the settled packet is gone from the frozen list \(the fresh-verdict filter\): ($loop_served2 | to json -r)"
}
if (($loop_rec2 | get -o settle_visit | default {}) != {visits: 2, remaining: 1}) {
    fail $"the visit marker advances: ($loop_rec2 | to json -r | str substring 0..300)"
}
let m2 = (do $agent_mark_loop $LOOP_D)
if $m2.exit_code != 0 {
    fail $"the loop lap's second agent firing must mark: ($m2.stderr | str substring 0..200)"
}
let loop_c2 = (drive-envelope ($SCRIPTS_DIR | path join "settle.nu") $loop_state [] $SETTLE_RUN $"((loop-stdin $loop_rec2))\n")
if ($loop_c2.envelope | get -o preferred_next_label) != "Queue settled" {
    fail $"the consumed list routes onward — the loop ends on the packet list, not the budget: ($loop_c2.envelope | get -o preferred_next_label)"
}
# Two packets, two agent firings, three settle visits: no third firing
# on a settled run was ever possible — each packet left the frozen list
# at the visit after its mark.
let loop_marks = ((open --raw $loop_state | from json | get -o marks | default []) | where {|m| $m.runId in [$LOOP_C, $LOOP_D] })
if ($loop_marks | length) != 2 {
    fail $"exactly one verdict per packet — no flip-flop \(work#2165\): ($loop_marks | to json -r)"
}

end-fail-gate
