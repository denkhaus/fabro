#!/usr/bin/env nu
# Smoke test for the triager sweep (ADR-0044, denkhaus/work#1775):
# drives sweep.nu end to end through the channel shim — the feed is
# read PER CATEGORY (painpoint + deferred, one call each), the
# deferred-born records ride the same worklist as packets carrying
# their category, filed records and notes never enter the packets, and
# duplicate fact heads collapse (the engine-retry dedupe). The routing
# envelope stays the graph's contract byte-for-byte. No live server:
# the shim fakes every door.
#
# Grouping (work#1912): same-shape records share ONE packet — machine
# heads group on their fact class, prose with a `<token>:` first-token
# convention groups on that token, plain prose stays a singleton. The
# recording run id is NOT the key (the flood's records came from
# different merger passes); every packet carries its members as
# (run_id, seq) pairs — the judgment pass dispositions per member.

const SCRIPTS_DIR = (path self | path dirname)

use ../../../scripts/lib/smoke_harness.nu [
    start-fail-log, fail, end-fail-gate, write-shim-state, drive, refuses-missing-server
]
load-env {SMOKE_FAIL_LOG: (start-fail-log 'triager-sweep-smoke')}

# The fixture worklist: the sweep's OWN run (the set-title target,
# FABRO_RUN_ID) and one recording run whose records cover every class.
const SWEEP_RUN = "01TRIAGERSWEEP00000000000000A"

let state = (mktemp -t triager-sweep.XXXXXX.json)
write-shim-state $state {
    items: [], claims: [], nextKey: 9301, log: [],
    runs: [
        {runId: $SWEEP_RUN, workflowSlug: "triager", status: "running"}
    ],
    observations: [
        # The untriaged painpoint: enters the packets.
        {runId: "01RUN0000000000000000000001", seq: 1, recorded_at: "2026-11-28T09:00:00Z", category: "painpoint", text: "the gate refused every push\nbecause a run PR stayed open"}
        # The SAME fact head re-recorded (an engine retry): collapses.
        {runId: "01RUN0000000000000000000001", seq: 2, recorded_at: "2026-11-28T09:00:05Z", category: "painpoint", text: "the gate refused every push\nbecause a run PR stayed open"}
        # A filed painpoint: off the worklist (the feed filters it).
        {runId: "01RUN0000000000000000000001", seq: 3, recorded_at: "2026-11-28T09:01:00Z", category: "painpoint", text: "already filed friction", triage: "filed"}
        # The untriaged deferred (work#1775): enters the packets WITH
        # its category.
        {runId: "01RUN0000000000000000000001", seq: 4, recorded_at: "2026-11-28T09:02:00Z", category: "deferred", text: "deferred: bump the toolchain image after the release\nwindows stay open"}
        # A filed deferred: off the worklist.
        {runId: "01RUN0000000000000000000001", seq: 5, recorded_at: "2026-11-28T09:03:00Z", category: "deferred", text: "deferred: regen the TS client\nand confirm the fonts", triage: "filed"}
        # A note: never swept (the triager's verdict channel, not its
        # worklist).
        {runId: "01RUN0000000000000000000001", seq: 6, recorded_at: "2026-11-28T09:04:00Z", category: "note", text: "nothing durable to record"}
    ],
}

# --- Arm 0: the missing-server refusal stays loud (the fact failure
# discipline's outermost half).
refuses-missing-server ($SCRIPTS_DIR | path join "sweep.nu") $state

# --- Arm 1: the sweep drive (engine mode, no --smoke: the routing
# envelope must land on stdout).
let sweep = (drive ($SCRIPTS_DIR | path join "sweep.nu") $state [] $SWEEP_RUN)
if $sweep.exit_code != 0 {
    fail $"the sweep must exit green over the fixture feed: ($sweep.stderr | str substring 0..300)"
}
let envelope = (try { $sweep.stdout | lines | compact | where {|l| $l | str starts-with '{'} | last | from json } catch { null })
if $envelope == null {
    fail $"the sweep must print its routing envelope JSON: ($sweep.stdout | str substring 0..300)"
}
if ($envelope | get -o preferred_next_label) != "Painpoints pending triage" {
    fail $"the non-empty feed must route through the graph's pending-triage label byte-for-byte: ($envelope | get -o preferred_next_label)"
}
let packets = ($envelope | get -o context_updates | default {} | get -o "output.triage" | default {} | get -o packets | default [])
if ($packets | length) != 2 {
    fail $"exactly two packets expected — one painpoint + one deferred: ($packets | to json -r | str substring 0..400)"
}

# --- Arm 2: the painpoint packet is the DEDUPED untriaged record, and
# the deferred packet rides with its category.
let pain = ($packets | where {|p| $p.category == "painpoint"})
let def = ($packets | where {|p| $p.category == "deferred"})
if ($pain | length) != 1 {
    fail $"the duplicate painpoint fact heads must collapse to one packet: ($pain | to json -r)"
}
if $pain.0.seq != 1 {
    fail $"the painpoint packet must be the untriaged seq 1, not the filed one: ($pain.0 | to json -r)"
}
if ($def | length) != 1 {
    fail $"the deferred record must ride the worklist as a packet \(work#1775\): ($def | to json -r)"
}
if $def.0.seq != 4 {
    fail $"the deferred packet must be the untriaged seq 4, not the filed one: ($def.0 | to json -r)"
}
for packet in $packets {
    for field in [run_id seq recorded_at text category] {
        if ($packet | get -o $field) == null {
            fail $"every packet carries ($field) — the judgment pass reads it: ($packet | to json -r)"
        }
    }
}

# --- Arm 3: the feed is read PER CATEGORY — exactly two feed calls,
# one painpoint, one deferred, both untriaged, oldest first.
let feeds = ((open --raw $state | from json | get -o log | default [])
    | where {|e| ($e.argv | any {|token| $token == "feed"})})
if ($feeds | length) != 2 {
    fail $"exactly two feed reads expected — one painpoint, one deferred: ($feeds | to json -r | str substring 0..400)"
}
let categories = ($feeds | each {|e| $e.flags.category } | sort)
if $categories != ["deferred", "painpoint"] {
    fail $"the feed reads must split per category: ($categories | to json -r)"
}
for feed in $feeds {
    if $feed.flags.triage != "untriaged" {
        fail $"the sweep's worklist is the untriaged feed only: ($feed.flags | to json -r)"
    }
    if $feed.flags.sort != "recorded" {
        fail $"the sweep reads oldest first: ($feed.flags | to json -r)"
    }
}

# --- Arm 4: the pass title names both categories' shares (the board
# tile, #1159 follow-through).
let title = ((open --raw $state | from json | get -o runs | default [])
    | where {|r| $r.runId == $SWEEP_RUN} | get -o 0 | default {} | get -o title | default '')
if not ($title | str contains '1 painpoint') {
    fail $"the pass title must carry the painpoint share: ($title)"
}
if not ($title | str contains '1 deferred') {
    fail $"the pass title must carry the deferred share \(work#1775\): ($title)"
}

# --- Arm 5: the empty feed routes through the graph's Feed-empty exit
# byte-for-byte (the graph matches preferred_label exactly).
let empty_state = (mktemp -t triager-sweep-empty.XXXXXX.json)
write-shim-state $empty_state {
    items: [], claims: [], nextKey: 9302, log: [],
    runs: [{runId: $SWEEP_RUN, workflowSlug: "triager", status: "running"}],
    observations: [
        {runId: "01RUN0000000000000000000001", seq: 1, category: "note", text: "nothing durable to record"}
    ],
}
let empty = (drive ($SCRIPTS_DIR | path join "sweep.nu") $empty_state [] $SWEEP_RUN)
if $empty.exit_code != 0 {
    fail $"the sweep must exit green over an empty worklist: ($empty.stderr | str substring 0..300)"
}
let empty_envelope = (try { $empty.stdout | lines | compact | where {|l| $l | str starts-with '{'} | last | from json } catch { null })
if ($empty_envelope | get -o preferred_next_label) != "Feed empty" {
    fail $"the empty feed must route through the graph's Feed-empty label byte-for-byte: ($empty_envelope | get -o preferred_next_label)"
}
let empty_packets = ($empty_envelope | get -o context_updates | default {} | get -o "output.triage" | default {} | get -o packets | default [])
if ($empty_packets | length) != 0 {
    fail $"a note-only feed must sweep no packets: ($empty_packets | to json -r)"
}

# --- Arm 6: the grouping (work#1912) — same-shape records share ONE
# packet, members listed as (run_id, seq) pairs. The flood shape: three
# parked-conflict notes from THREE different recording runs (the
# recording run id cannot be the key), two machine heads sharing the
# fact class with different tails, one plain prose singleton.
let group_state = (mktemp -t triager-sweep-group.XXXXXX.json)
write-shim-state $group_state {
    items: [], claims: [], nextKey: 9303, log: [],
    runs: [{runId: $SWEEP_RUN, workflowSlug: "triager", status: "running"}],
    observations: [
        {runId: "01MERGERPASS0000000000001", seq: 1, recorded_at: "2026-12-03T10:00:00Z", category: "painpoint", text: "parked-conflict: run 01M8PYCQ has no pull request — the merge door answers merge_no_pull_request"}
        {runId: "01MERGERPASS0000000000002", seq: 1, recorded_at: "2026-12-03T10:40:00Z", category: "painpoint", text: "parked-conflict: the publish_blocked run blocks again — branch tip moved since the last lap"}
        {runId: "01MERGERPASS0000000000003", seq: 2, recorded_at: "2026-12-03T11:10:00Z", category: "painpoint", text: "parked-conflict: the conflict persists — republish or archive is owed"}
        {runId: "01ADJRUN000000000000000001", seq: 5, recorded_at: "2026-12-03T11:20:00Z", category: "painpoint", text: "fact=lane-drained lane=develop checked=12"}
        {runId: "01ADJRUN000000000000000002", seq: 7, recorded_at: "2026-12-03T11:35:00Z", category: "painpoint", text: "fact=lane-drained lane=loop checked=4"}
        {runId: "01SOMERUN000000000000000001", seq: 9, recorded_at: "2026-12-03T12:00:00Z", category: "painpoint", text: "the board looked empty after the filter change"}
    ],
}
let grouped = (drive ($SCRIPTS_DIR | path join "sweep.nu") $group_state [] $SWEEP_RUN)
if $grouped.exit_code != 0 {
    fail $"the sweep must exit green over the grouping fixture: ($grouped.stderr | str substring 0..300)"
}
let group_envelope = (try { $grouped.stdout | lines | compact | where {|l| $l | str starts-with '{'} | last | from json } catch { null })
let group_packets = ($group_envelope | get -o context_updates | default {} | get -o "output.triage" | default {} | get -o packets | default [])
if ($group_packets | length) != 3 {
    fail $"three packets expected — the conflict trio, the drained pair, the prose singleton: ($group_packets | to json -r | str substring 0..500)"
}
let conflict = ($group_packets | where {|p| ($p.text | str starts-with 'parked-conflict:')})
if ($conflict | length) != 1 {
    fail $"the parked-conflict records must share ONE packet \(work#1912\): ($conflict | to json -r)"
}
let conflict_members = ($conflict.0 | get -o members | default [])
if ($conflict_members | length) != 3 {
    fail $"the conflict packet must list all three members as \(run_id, seq\) pairs: ($conflict_members | to json -r)"
}
if ($conflict_members.0.run_id != "01MERGERPASS0000000000001") or ($conflict_members.0.seq != 1) {
    fail $"the first member must be the oldest record \(the feed's order\): ($conflict_members.0 | to json -r)"
}
if ($conflict_members.2.run_id != "01MERGERPASS0000000000003") or ($conflict_members.2.seq != 2) {
    fail $"the last member must be the newest conflict record: ($conflict_members.2 | to json -r)"
}
if $conflict.0.run_id != "01MERGERPASS0000000000001" {
    fail $"the packet's summary fields must be the first member's: ($conflict.0 | to json -r)"
}
if $conflict.0.category != "painpoint" {
    fail $"the group packet carries its category: ($conflict.0 | to json -r)"
}
let drained = ($group_packets | where {|p| ($p.text | str starts-with 'fact=lane-drained')})
if ($drained | length) != 1 {
    fail $"machine heads sharing the fact class must group despite differing tails: ($drained | to json -r)"
}
if (($drained.0 | get -o members | default [] | length) != 2) {
    fail $"the drained packet must list both machine-head members: ($drained.0 | to json -r)"
}
let singleton = ($group_packets | where {|p| ($p.text | str starts-with 'the board looked empty')})
if ($singleton | length) != 1 {
    fail $"plain prose without a class token stays its own packet: ($singleton | to json -r)"
}
if (($singleton.0 | get -o members | default [] | length) != 1) {
    fail $"a singleton packet carries exactly its own member: ($singleton.0 | to json -r)"
}

end-fail-gate
