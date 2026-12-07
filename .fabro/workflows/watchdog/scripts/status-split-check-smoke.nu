#!/usr/bin/env nu
# Smoke test for the watchdog status-split check (denkhaus/work#1752):
# drives status-split-check.nu end to end through the channel shim —
# the read-door arms. A clean population (conclusion and fold agreeing
# in both the green and the red polarity, plus non-comparable halves)
# stays SILENT and green; a split alarms in EITHER direction (engine
# green / fold red — the #822/#845 class; engine red / fold green —
# the #1586 inverse); a split outside the declared scan window stays
# silent (the window the workflow.toml declares bounds the scan); and
# the graph + declaration pins hold the rule's shape (the split_check
# node fails the run AT the stage, the window is declared in the
# workflow's own workflow.toml, no engine surface). No live server: the
# shim fakes the ps/inspect doors.

const SCRIPTS_DIR = (path self | path dirname)

use ../../../scripts/lib/smoke_harness.nu [start-fail-log, fail, end-fail-gate, write-shim-state, drive, refuses-missing-server]
load-env {SMOKE_FAIL_LOG: (start-fail-log 'watchdog-status-split-check-smoke')}

# --- Arm 1: clean terminals stay silent. Green/green, red/red, a
# partially-succeeded conclusion over a green fold (StageOutcome's own
# is_successful), a human_needed fold (no engine counterpart polarity),
# and a failed fold with no conclusion record — none of these is a
# split: the run exits 0 and prints the healthy preferred label.
let own1 = "01WATCHDOG000000000000000B1"
let clean_state = (mktemp -t watchdog-split-clean.XXXXXX.json)
write-shim-state $clean_state {items: [], claims: [], nextKey: 9200, log: [], marks: [], observations: [], radius: {}, automations: [], runs: [
    {runId: "01GREENOK0000000000000000A", workflowSlug: "develop", status: "succeeded", startedMinutesAgo: 20, wallMs: 600000, conclusionStatus: "succeeded", concludedMinutesAgo: 10}
    {runId: "01REDRED000000000000000000A", workflowSlug: "adjudicator", status: "failed", statusReason: "soft_stop", startedMinutesAgo: 30, wallMs: 300000, conclusionStatus: "failed", concludedMinutesAgo: 25}
    {runId: "01PARTIAL00000000000000000A", workflowSlug: "merger", status: "succeeded", startedMinutesAgo: 40, wallMs: 300000, conclusionStatus: "partially_succeeded", concludedMinutesAgo: 35}
    {runId: "01HUMANK000000000000000000A", workflowSlug: "develop", status: "human_needed", startedMinutesAgo: 50, wallMs: 300000, conclusionStatus: "succeeded", concludedMinutesAgo: 45}
    {runId: "01NOCONC000000000000000000A", workflowSlug: "triager", status: "failed", statusReason: "soft_stop", startedMinutesAgo: 60, wallMs: 300000}
    # A still-running pass is never a candidate.
    {runId: "01RUNNING00000000000000000A", workflowSlug: "develop", status: "running", startedMinutesAgo: 5}
    # The watchdog's OWN run: the set-title target (FABRO_RUN_ID).
    {runId: $own1, workflowSlug: "watchdog", status: "running", startedMinutesAgo: 0}
]}
let clean = (drive ($SCRIPTS_DIR | path join "status-split-check.nu") $clean_state [] $own1)
if $clean.exit_code != 0 {
    fail $"agreeing terminals must stay silent and green: ($clean.stderr | str substring 0..300)"
}
if not ($clean.stdout | str contains 'no status splits') {
    fail $"the healthy line must print the no-split outcome: ($clean.stdout | str substring 0..300)"
}
if not ($clean.stdout | str contains 'preferred_label: "No status splits"') {
    fail $"the healthy pass must print the routing label: ($clean.stdout | str substring 0..300)"
}
if ($clean.stdout | str contains 'STATUS SPLIT') {
    fail $"an agreeing population must never alarm: ($clean.stdout | str substring 0..300)"
}
let clean_title = (open --raw $clean_state | from json | get runs | where runId == $own1 | get 0.title)
if not ($clean_title | str contains 'no status splits') {
    fail $"the healthy pass must title the run with the no-split outcome: ($clean_title)"
}

# --- Arm 2: THE SPLIT, engine green / fold red (the naming incident's
# direction, #822/#845): the conclusion reads succeeded while the fold
# classifies failed(soft_stop). The check ALARMS: exit 1, the alarm
# names the run and both halves, the title carries STATUS SPLIT.
let own2 = "01WATCHDOG000000000000000B2"
let split_state = (mktemp -t watchdog-split-red.XXXXXX.json)
write-shim-state $split_state {items: [], claims: [], nextKey: 9201, log: [], marks: [], observations: [], radius: {}, automations: [], runs: [
    {runId: "01SPLITR00000000000000000A", workflowSlug: "develop", status: "failed", statusReason: "soft_stop", startedMinutesAgo: 20, wallMs: 600000, conclusionStatus: "succeeded", concludedMinutesAgo: 10}
    # Clean terminals beside the split: the alarm names the split only.
    {runId: "01CLEANB00000000000000000A", workflowSlug: "merger", status: "succeeded", startedMinutesAgo: 30, wallMs: 300000, conclusionStatus: "succeeded", concludedMinutesAgo: 25}
    {runId: $own2, workflowSlug: "watchdog", status: "running", startedMinutesAgo: 0}
]}
let split = (drive ($SCRIPTS_DIR | path join "status-split-check.nu") $split_state [] $own2)
if $split.exit_code == 0 {
    fail "an engine-green/fold-red split must exit non-zero — the red run IS the alarm"
}
if not ($split.stderr | str contains 'STATUS SPLIT') {
    fail $"the alarm must say STATUS SPLIT: ($split.stderr | str substring 0..300)"
}
if not ($split.stderr | str contains '01SPLITR') {
    fail $"the alarm must name the split run: ($split.stderr | str substring 0..300)"
}
if not ($split.stderr | str contains 'conclusion (succeeded) vs fold (failed)') {
    fail $"the alarm must name both halves of the split: ($split.stderr | str substring 0..300)"
}
if ($split.stderr | str contains '01CLEANB') {
    fail $"a clean run must never ride along into the alarm: ($split.stderr | str substring 0..300)"
}
let split_title = (open --raw $split_state | from json | get runs | where runId == $own2 | get 0.title)
if not ($split_title | str contains 'STATUS SPLIT') {
    fail $"the split pass must title the run with the SPLIT outcome: ($split_title)"
}
if not ($split_title | str contains '01SPLITR') {
    fail $"the split title must name the split run: ($split_title)"
}
if ($split.stdout | str contains 'preferred_label') {
    fail $"a split must never print the healthy routing label: ($split.stdout | str substring 0..300)"
}

# --- Arm 3: THE INVERSE split, engine red / fold green (#1586: a
# plain-succeeded fold over a failed conclusion). Still an alarm.
let own3 = "01WATCHDOG000000000000000B3"
let inverse_state = (mktemp -t watchdog-split-inv.XXXXXX.json)
write-shim-state $inverse_state {items: [], claims: [], nextKey: 9202, log: [], marks: [], observations: [], radius: {}, automations: [], runs: [
    {runId: "01SPLITI00000000000000000A", workflowSlug: "develop", status: "succeeded", startedMinutesAgo: 15, wallMs: 300000, conclusionStatus: "failed", concludedMinutesAgo: 10}
    {runId: $own3, workflowSlug: "watchdog", status: "running", startedMinutesAgo: 0}
]}
let inverse = (drive ($SCRIPTS_DIR | path join "status-split-check.nu") $inverse_state [] $own3)
if $inverse.exit_code == 0 {
    fail "an engine-red/fold-green split must exit non-zero — the inverse direction alarms too"
}
if not ($inverse.stderr | str contains 'STATUS SPLIT') {
    fail $"the inverse alarm must say STATUS SPLIT: ($inverse.stderr | str substring 0..300)"
}
if not ($inverse.stderr | str contains 'conclusion (failed) vs fold (succeeded)') {
    fail $"the inverse alarm must name both halves: ($inverse.stderr | str substring 0..300)"
}

# --- Arm 4: outside the declared window, a split stays silent: the
# scan window the workflow.toml declares ([watchdog.split_scan]
# window_minutes) bounds the sweep — a week-old split was a previous
# pass's catch, never this one's.
let own4 = "01WATCHDOG000000000000000B4"
let outside_state = (mktemp -t watchdog-split-out.XXXXXX.json)
write-shim-state $outside_state {items: [], claims: [], nextKey: 9203, log: [], marks: [], observations: [], radius: {}, automations: [], runs: [
    {runId: "01OLDSPL00000000000000000A", workflowSlug: "develop", status: "failed", statusReason: "soft_stop", startedMinutesAgo: 10080, wallMs: 600000, conclusionStatus: "succeeded", concludedMinutesAgo: 10070}
    {runId: $own4, workflowSlug: "watchdog", status: "running", startedMinutesAgo: 0}
]}
let outside = (drive ($SCRIPTS_DIR | path join "status-split-check.nu") $outside_state [] $own4)
if $outside.exit_code != 0 {
    fail $"a split outside the scan window must stay silent: ($outside.stderr | str substring 0..300)"
}
if not ($outside.stdout | str contains 'preferred_label: "No status splits"') {
    fail $"the outside-window pass is still a healthy routing outcome: ($outside.stdout | str substring 0..300)"
}

# --- Arm 5: the channel guard — with FABRO_SERVER hidden the script
# refuses loudly at the work-channel guard, exit 1 (the harness's
# shared negative arm).
refuses-missing-server ($SCRIPTS_DIR | path join "status-split-check.nu") $clean_state

# --- Arm 6: the declaration + graph pins. The window is declared in
# THIS workflow's workflow.toml (positive minutes), and the
# workflow.fabro wires the split_check stage with the work#1168 class:
# on_failure="exit" (the alarm fails the run AT the stage), a
# preferred_label conditional edge, a soft fallback edge, and NO
# outcome=... absorber edge.
let window_minutes = (open ($SCRIPTS_DIR | path join '..' 'workflow.toml') | get -o watchdog | default {} | get -o split_scan | default {} | get -o window_minutes | default null)
if $window_minutes == null or ($window_minutes <= 0) {
    fail $"the workflow.toml must declare a positive [watchdog.split_scan] window_minutes — got ($window_minutes)"
}
if ($window_minutes < 120) {
    fail $"the scan window \(($window_minutes) minutes\) must span at least two hourly ticks — one skipped pass would lose a split"
}
let graph_lines = (open --raw ($SCRIPTS_DIR | path join '..' 'workflow.fabro') | lines)
let split_at = ($graph_lines | enumerate | where {|it| $it.item | str contains 'split_check ['} | get -o 0 | default null)
if $split_at == null {
    fail 'the watchdog graph lost the split_check node — the status-split rule has no stage'
}
mut split_block = []
for it in ($graph_lines | enumerate) {
    if $it.index >= $split_at.index {
        if ($it.item | str trim) == ']' { break }
        $split_block = ($split_block | append $it.item)
    }
}
if not ($split_block | any {|l| $l | str contains 'status-split-check.nu'}) {
    fail 'the split_check node lost its script — the rule must run the split-check script'
}
if not ($split_block | any {|l| $l | str contains 'on_failure="exit"'}) {
    fail 'the split_check node lost on_failure="exit" — a split would route onward instead of reddening the run AT the stage (work#1168 class)'
}
let split_edges = ($graph_lines | where {|l| ($l | str trim | str starts-with 'split_check ->') })
if ($split_edges | length) < 2 {
    fail 'the split_check node lost its exit edges — the healthy route and the soft fallback must both exist'
}
let absorber = ($split_edges | where {|l| $l | str contains 'condition="outcome' })
if ($absorber | is-not-empty) {
    for line in $absorber {
        print -e $"the absorber edge class regrew in workflow.fabro: ($line | str trim)"
    }
    fail 'an outcome=... conditional edge on split_check is an ABSORBER — route red via on_failure=exit instead (work#1168 class)'
}
if not ($split_edges | any {|l| $l | str contains 'preferred_label=\"No status splits\"'}) {
    fail 'the healthy preferred_label conditional edge is gone — green must route explicitly, not by accident'
}

end-fail-gate
print 'watchdog-status-split-check-smoke: ok — clean terminals silent, both split directions alarm, the window bounds the scan, the declaration and graph pins hold'
