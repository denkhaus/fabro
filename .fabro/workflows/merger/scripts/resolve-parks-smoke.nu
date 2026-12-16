#!/usr/bin/env nu
# Smoke test for the merger's park-resolve stage (denkhaus/work#2329):
# drives resolve-parks.nu end to end through the channel shim. The stage
# reads the default run listing, picks every resumable park whatever
# workflow parked it, and drives the run-resolve door once per park: a
# green park and a failed soft-stop park settle to their RECORDED verdict,
# a conclusion-less park is left alone and NAMED, an active block and a
# live run never reach the door. The graph contract is pinned beside it:
# a "parks only" lap (the fast path's Queue empty route) and a settled
# agent pass both reach the park-resolve stage, which only exits —
# nothing in the stage's outbound calls archives or deletes a run (the
# merger is no reaper, ADR-0061 decision 6).

const SCRIPTS_DIR = (path self | path dirname)

use ../../../scripts/lib/smoke_harness.nu [
    start-fail-log, fail, end-fail-gate, write-shim-state, drive, refuses-missing-server, pin-argvs
]
load-env {SMOKE_FAIL_LOG: (start-fail-log 'merger-park-resolve-smoke')}

# The stage's OWN run (FABRO_RUN_ID): the merger lap, never a park.
const MERGER_RUN = "01MERGER00000000000000000A"
# ULID-shaped fixture ids (no I/L/O/U).
const PARK_GREEN = "01PARKGRN0000000000000000A"
const PARK_FAILED = "01PARKRED0000000000000000B"
const PARK_NO_VERDICT = "01PARKNONE000000000000000C"
const ASKING_RUN = "01ASKING00000000000000000D"
const LIVE_RUN = "01LIVERUN00000000000000000E"

let state = (mktemp -t merger-park-resolve.XXXXXX.json)
write-shim-state $state {
    items: [], claims: [], nextKey: 9601, log: [],
    runs: [
        {runId: $MERGER_RUN, workflowSlug: "merger", status: "running"}
        # A develop park on a settled merge verdict: the production
        # shape (the 2026-12-16 backlog sat on merge=refused parks).
        {runId: $PARK_GREEN, workflowSlug: "develop", status: "blocked(parked)", conclusion: "succeeded(completed)"}
        # Another gear's soft-stopped lap with a recorded failure: the
        # same pass resolves it (acceptance: every resumable park).
        {runId: $PARK_FAILED, workflowSlug: "adjudicator", status: "blocked(soft_stop)", conclusion: "failed(workflow_error)"}
        # A park that recorded no verdict: the door refuses it typed.
        {runId: $PARK_NO_VERDICT, workflowSlug: "develop", status: "blocked(parked)", conclusion: null}
        {runId: $ASKING_RUN, workflowSlug: "develop", status: "blocked(human_input_required)"}
        {runId: $LIVE_RUN, workflowSlug: "develop", status: "running"}
    ],
    observations: [],
}

# --- The pure park filter: the wire shape (the RunStatus object) and
# the shim's spelling both read; an archived row, an active block, a
# quota park's sibling spellings, and a terminal row sort out.
use resolve-parks.nu park-reason
if (park-reason {run_id: "x", status: {kind: "blocked", blocked_reason: "parked"}}) != "parked" {
    fail "the wire shape's parked row must read as a resumable park"
}
if (park-reason {run_id: "x", status: {kind: "blocked", blocked_reason: "soft_stop"}}) != "soft_stop" {
    fail "the wire shape's soft_stop row must read as a resumable park"
}
if (park-reason {run_id: "x", status: {kind: "blocked", blocked_reason: "quota_rate_limit"}}) != "quota_rate_limit" {
    fail "the wire shape's quota park must read as a resumable park"
}
if (park-reason {run_id: "x", status: {kind: "blocked", blocked_reason: "human_input_required"}}) != null {
    fail "an active block is no resumable park"
}
if (park-reason {run_id: "x", status: {kind: "blocked", blocked_reason: "owner_pending"}}) != null {
    fail "an owner park is no resumable park the resolve door settles"
}
if (park-reason {run_id: "x", status: {kind: "succeeded", reason: "completed"}}) != null {
    fail "a terminal row is no park"
}
if (park-reason {run_id: "x", status: {kind: "blocked", blocked_reason: "parked"}, archived: true}) != null {
    fail "an archived park is out of circulation"
}

# --- The drive: one lap over the fixture.
let lap = (drive ($SCRIPTS_DIR | path join "resolve-parks.nu") $state [] $MERGER_RUN)
if $lap.exit_code != 0 {
    fail $"the park-resolve lap must exit green: ($lap.stderr | str substring 0..300)"
}
let after = (open --raw $state | from json)
let log = ($after | get -o log | default [])
let resolves = ($log | where {|l| (($l.argv | get -o 0 | default '') == 'run') and (($l.argv | get -o 1 | default '') == 'resolve') })
let targets = ($resolves | each {|l| $l.argv | get -o 2 | default '' })
for park in [$PARK_GREEN $PARK_FAILED $PARK_NO_VERDICT] {
    if ($park not-in $targets) {
        fail $"every resumable park drives the resolve door once, whatever workflow parked it: ($targets | to json -r)"
    }
}
for stranger in [$ASKING_RUN $LIVE_RUN $MERGER_RUN] {
    if ($stranger in $targets) {
        fail $"an active block, a live run, the lap own run never reach the door: ($targets | to json -r)"
    }
}
if ($resolves | length) != 3 {
    fail $"exactly one door call per park — no re-drive: ($resolves | length) calls"
}
# The listing is the one read; nothing else left the stage.
let listings = ($log | where {|l| ($l.argv | get -o 0 | default '') == 'ps' })
if ($listings | length) != 1 {
    fail $"the stage reads the run listing exactly once: ($listings | length) reads"
}
# THE NO-REAPER PIN: no outbound call archives or deletes a run.
let reaper_calls = ($log | where {|l|
    let argv = ($l.argv | default [] | each { into string })
    ('archive' in $argv) or ('rm' in $argv) or ('delete' in $argv) or ('remove' in $argv)
})
if ($reaper_calls | is-not-empty) {
    fail $"THE MERGER IS NO REAPER, ADR-0061 decision 6: ($reaper_calls | to json -r)"
}
# Every park settled to its RECORDED verdict; the conclusion-less park
# and the non-parks are untouched.
let runs_after = ($after | get -o runs | default [])
def status-of [runs: list<any>, id: string]: nothing -> any {
    $runs | where {|r| $r.runId == $id} | get -o 0 | default {} | get -o status | default ''
}
if (status-of $runs_after $PARK_GREEN) != "succeeded(completed)" {
    fail $"the green park settles to its recorded verdict: ($runs_after | to json -r)"
}
if (status-of $runs_after $PARK_FAILED) != "failed(workflow_error)" {
    fail $"the soft-stop park settles to its RECORDED failure, never an invented one: ($runs_after | to json -r)"
}
if (status-of $runs_after $PARK_NO_VERDICT) != "blocked(parked)" {
    fail $"a park without a recorded verdict is left alone: ($runs_after | to json -r)"
}
if (status-of $runs_after $ASKING_RUN) != "blocked(human_input_required)" {
    fail $"the active block is untouched: ($runs_after | to json -r)"
}
if (status-of $runs_after $LIVE_RUN) != "running" {
    fail $"the live run is untouched: ($runs_after | to json -r)"
}
# The lap output names the park it did not settle.
if not (($lap.stdout | str contains $PARK_NO_VERDICT) and ($lap.stdout | str contains 'resolve_no_recorded_verdict')) {
    fail $"the lap output names the conclusion-less park and the door code: ($lap.stdout | str substring 0..400)"
}
if not ($lap.stdout | str contains 'parks resolved (2)') {
    fail $"the lap summary counts the resolved parks: ($lap.stdout | str substring 0..400)"
}

# --- The idempotent re-drive: a settled park is no candidate anymore;
# the remaining conclusion-less park is re-offered and refused again,
# never a stage failure.
let again = (drive ($SCRIPTS_DIR | path join "resolve-parks.nu") $state [] $MERGER_RUN)
if $again.exit_code != 0 {
    fail $"the second lap must exit green: ($again.stderr | str substring 0..300)"
}
let after_again = (open --raw $state | from json)
if (status-of ($after_again | get -o runs | default []) $PARK_GREEN) != "succeeded(completed)" {
    fail "a settled park stays settled across laps"
}

# --- The missing-identity arm: no FABRO_SERVER, no lap.
refuses-missing-server ($SCRIPTS_DIR | path join "resolve-parks.nu") $state

# --- The argv grammar against the REAL binary on a dead server.
do {
    let dead = "http://127.0.0.1:1"
    pin-argvs $dead [
        [ps --server $dead --json]
        [run resolve "01M5844J1FDD" --server $dead --json]
    ]
}

# --- The graph contract (the graph-contract-smoke pattern): a
# "parks only" lap and a settled agent pass both route into the
# park-resolve stage, and the stage's only outbound edges are exits.
let graph = (open --raw ($SCRIPTS_DIR | path dirname | path join 'workflow.fabro'))
let edges = ($graph | lines | where {|l| ($l | str trim) =~ '^(fast_path|resolve|park_resolve) ->' } | each { str trim })
for wanted in [
    'fast_path -> park_resolve [label='
    'resolve -> park_resolve [label='
    'park_resolve -> exit [label='
    'park_resolve -> exit [x.kind='
] {
    if not ($edges | any {|e| $e | str starts-with $wanted }) {
        fail $"the merger graph must carry an edge starting: ($wanted) — a parks-only lap must reach the park resolve: ($edges | str join '; ')"
    }
}
let labels = ($edges | where {|e| ($e | str contains 'Queue empty') or ($e | str contains 'Queue settled') } | each { str trim })
if not ($labels | all {|e| $e | str contains 'park_resolve' }) {
    fail $"the Queue empty and Queue settled routes reach the park resolve, never the exit directly: ($labels | str join '; ')"
}
let park_edges = ($edges | where {|e| $e | str starts-with 'park_resolve' })
if ($park_edges | length) != 2 or ($park_edges | any {|e| not ($e | str contains 'park_resolve -> exit') }) {
    fail $"the park-resolve stage has two edges, exits only: ($park_edges | str join '; ')"
}
# The stage's own node and script name no archive or delete door (the
# rest of the graph carries the word in prose only).
let node_lines = ($graph | lines | skip while {|l| not ($l | str trim | str starts-with 'park_resolve [' )} | skip 1 | take while {|l| not ($l | str trim | str starts-with ']') })
# Comment lines are prose; only code is searched.
let stage_text = (($node_lines ++ (open --raw ($SCRIPTS_DIR | path join 'resolve-parks.nu') | lines)) | where {|l| not ($l | str trim | str starts-with '#') } | str join '\n')
for reaper_word in ['fabro archive' 'runs rm' 'runs delete' 'archive-run' 'run archive' 'run rm' 'run delete'] {
    if ($stage_text | str contains $reaper_word) {
        fail $"THE MERGER IS NO REAPER: the park-resolve stage names ($reaper_word)"
    }
}

rm -f $state
end-fail-gate
print "merger-park-resolve-smoke: ok — every resumable park drives the resolve door once and settles to its recorded verdict, a conclusion-less park is left alone and named, non-parks never reach the door, no archive or delete call, argv grammar, parks-only and settled laps route into the stage"

# Sourcing resolve-parks.nu imports its `def main`; nu auto-invokes it
# after the top level runs — exit explicitly so the smoke never reaches it.
exit 0
