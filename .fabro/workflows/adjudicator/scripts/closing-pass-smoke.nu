#!/usr/bin/env nu
# Smoke test for the adjudicator closing pass (ADR-0039 stage E,
# denkhaus/work#1107): drives closing-pass.nu end to end through the
# channel shim — the verdict-flipped queue read (closable = enabled)
# lists exactly the merged runs, the empty-radius item CLOSES (the
# claim lands server-side), the open-radius item is DEFERRED by the
# radius pre-check BEFORE any close attempt (work#1450: the tracker
# radius is the deferral state — no close call, no churn), and an
# already-closed item's refusal is DONE, not a failure (the door's
# idempotence). No live server: the shim fakes every door; the argv
# grammar against the REAL parser is pinned below.
#
# work#2022 (the work#1538 incident): the closes-when proof guard — an
# item whose Closes-when names a proof OUTSIDE the pull request (a full
# workbench pass) is NOT closed by the closing pass until that proof is
# recorded on the item (an answer-channel comment). The RED-first pin:
# the bench-demand item with no recorded proof stays OPEN, gets NO
# close call, and the envelope NAMES the outstanding clause; the same
# shape with the proof on record closes normally. The pure helpers are
# unit-pinned beside the drive (bench, deploy-window and live-proof
# clauses, token join, plain bodies pass through).
#
# work#2122 (the starvation family): the refused-entry shape — the
# worklist's FIRST entry is a re-claimed item whose door refuses the
# close ([close_not_closable]: an earlier lap's run carries
# closable=enabled, the newer lap's run — verdict-none, PR open — holds
# the live claim). The entry DEFERS, the stage SUCCEEDS, and the
# closable-enabled entry BEHIND it still lands — one refused close
# never starves the sweep.
#
# work#2144: the admission pre-check now filters that shape BEFORE the
# door — the live-claims read answers already-closed (no live claim)
# and verdict-pending (live claim on a verdict-less run) without any
# close call — so the #2122 door-refusal backstop stays pinned as the
# race/provenance fallback, exercised by the filter's deferral lists
# instead of a door attempt.

const SCRIPTS_DIR = (path self | path dirname)

use ../../../scripts/lib/smoke_harness.nu [
    start-fail-log, fail, end-fail-gate, write-shim-state, drive, drive-envelope, refuses-missing-server, pin-argvs, shim-env, SHIM
]
load-env {SMOKE_FAIL_LOG: (start-fail-log 'adjudicator-closing-pass-smoke')}

# The fixture worklist: three closable-enabled develop runs — an
# empty-radius landing, an open-radius waiter, an already-closed re-entry
# — plus a pending run (the verdict filter keeps it out) and a smoke
# workflow's run (the workflow filter keeps it out).
const ADJUDICATOR_RUN = "01ADJUDICATOR00000000000000A"
# work#2022: the #1538-shaped closes-when — a full workbench pass is a
# proof OUTSIDE the pull request.
const BENCH_CLOSES_WHEN = "## Demand

Fix the filing.

## Closes when

A full workbench pass files ZERO work items into denkhaus/work and the production filing behavior is unchanged.
"
let state = (mktemp -t closing-pass.XXXXXX.json)
write-shim-state $state {
    items: [
        {itemKey: "denkhaus/work#1", title: "The clean landing", body: "the item body", state: "open", labels: []}
        {itemKey: "denkhaus/work#2", title: "The radius waiter", body: "the item body", state: "open", labels: []}
        {itemKey: "denkhaus/work#3", title: "Already landed", body: "the item body", state: "closed", labels: []}
        # work#1968: the verified park's item — no merger ever ran; the
        # agent pass's blocked review verified it and the pass lands
        # the close the review left open.
        {itemKey: "denkhaus/work#5", title: "Verified already landed", body: "the item body", state: "open", labels: []}
        # work#2022: the proof waiter — the closes-when names a full
        # workbench pass (outside the PR) and the item carries NO
        # recorded proof; it must stay open with the clause named.
        {itemKey: "denkhaus/work#6", title: "The bench-proof waiter", body: $BENCH_CLOSES_WHEN, state: "open", labels: []}
        # work#2022: the proof-recorded shape — the same closes-when
        # with the bench pass on record in the answer channel; it
        # closes normally.
        {itemKey: "denkhaus/work#7", title: "The bench-proof landed", body: $BENCH_CLOSES_WHEN, state: "open", labels: []}
        # work#2122: the re-claimed landing — the item an earlier lap's
        # run merged (closable=enabled) but a NEWER lap's run re-claimed
        # (verdict-none, PR open); the door refuses the close.
        {itemKey: "denkhaus/work#8", title: "The re-claimed landing", body: "the item body", state: "open", labels: []}
    ],
    claims: [
        # work#2144: the LIVE claims the admission pre-check reads — one
        # per open entry's item, mirroring the runs' claimedItem (the
        # shim's close door models the active claim the same way). The
        # already-closed #3 carries NO live claim (its claim ended when
        # it closed), and #8's live claim sits on the NEWER lap's run
        # (verdict-none) — the re-claimed shape the filter must catch.
        {claimId: "c0001", itemKey: "denkhaus/work#1", runId: "01LANDINGRUN0000000000000A", lane: "develop", state: "awaiting_merge", projectId: "fabro"}
        {claimId: "c0002", itemKey: "denkhaus/work#2", runId: "01RADIUSRUN00000000000000B", lane: "develop", state: "awaiting_merge", projectId: "fabro"}
        {claimId: "c0005", itemKey: "denkhaus/work#5", runId: "01VERIFIEDRUN00000000000F", lane: "develop", state: "active", projectId: "fabro"}
        {claimId: "c0006", itemKey: "denkhaus/work#6", runId: "01BENCHWAITER00000000000G", lane: "develop", state: "awaiting_merge", projectId: "fabro"}
        {claimId: "c0007", itemKey: "denkhaus/work#7", runId: "01BENCHLANDED00000000000H", lane: "develop", state: "awaiting_merge", projectId: "fabro"}
        {claimId: "c0008", itemKey: "denkhaus/work#8", runId: "01RECLAIMED00000000000000K", lane: "develop", state: "active", projectId: "fabro"}
    ],
    nextKey: 9001,
    log: [],
    runs: [
        # work#2122: the refused entry FIRST — a closable-enabled entry
        # behind it proves the deferral never starves the sweep.
        {runId: "01MERGEDOLD00000000000000J", workflowSlug: "develop", status: "succeeded", title: "the earlier lap's merged run", pullRequest: {owner: "denkhaus", repo: "fabro", number: 606}, claimedItem: "denkhaus/work#8", project: "fabro"}
        {runId: "01RECLAIMED00000000000000K", workflowSlug: "develop", status: "succeeded", title: "the newer lap's re-claimed run", pullRequest: {owner: "denkhaus", repo: "fabro", number: 607}, claimedItem: "denkhaus/work#8", project: "fabro"}
        {runId: "01LANDINGRUN0000000000000A", workflowSlug: "develop", status: "succeeded", title: "the clean landing run", pullRequest: {owner: "denkhaus", repo: "fabro", number: 601}, claimedItem: "denkhaus/work#1", project: "fabro"}
        {runId: "01RADIUSRUN00000000000000B", workflowSlug: "develop", status: "succeeded", title: "the radius waiter run", pullRequest: {owner: "denkhaus", repo: "fabro", number: 602}, claimedItem: "denkhaus/work#2", project: "fabro"}
        {runId: "01CLOSEDRUN00000000000000C", workflowSlug: "develop", status: "succeeded", title: "the already-landed re-entry", pullRequest: {owner: "denkhaus", repo: "fabro", number: 603}, claimedItem: "denkhaus/work#3", project: "fabro"}
        {runId: "01VERIFIEDRUN00000000000F", workflowSlug: "develop", status: "succeeded", title: "the verified park", pullRequest: null, claimedItem: "denkhaus/work#5", project: "fabro"}
        {runId: "01BENCHWAITER00000000000G", workflowSlug: "develop", status: "succeeded", title: "the bench-proof waiter run", pullRequest: {owner: "denkhaus", repo: "fabro", number: 604}, claimedItem: "denkhaus/work#6", project: "fabro"}
        {runId: "01BENCHLANDED00000000000H", workflowSlug: "develop", status: "succeeded", title: "the bench-proof landed run", pullRequest: {owner: "denkhaus", repo: "fabro", number: 605}, claimedItem: "denkhaus/work#7", project: "fabro"}
        {runId: "01PENDINGRUN0000000000000D", workflowSlug: "develop", status: "succeeded", title: "not yet merged", claimedItem: null, project: null}
        {runId: "01SMOKERUN00000000000000E", workflowSlug: "smoke", status: "succeeded", title: "another workflow's run", claimedItem: null, project: null}
    ],
    marks: [
        {runId: "01LANDINGRUN0000000000000A", field: "closable", verdict: "enabled", byRun: "01PREVMERGER00000000000000F"}
        {runId: "01RADIUSRUN00000000000000B", field: "closable", verdict: "enabled", byRun: "01PREVMERGER00000000000000F"}
        {runId: "01CLOSEDRUN00000000000000C", field: "closable", verdict: "enabled", byRun: "01PREVMERGER00000000000000F"}
        {runId: "01PENDINGRUN0000000000000D", field: "closable", verdict: "pending", byRun: "01PREVMERGER00000000000000F"}
        {runId: "01BENCHWAITER00000000000G", field: "closable", verdict: "enabled", byRun: "01PREVMERGER00000000000000F"}
        {runId: "01BENCHLANDED00000000000H", field: "closable", verdict: "enabled", byRun: "01PREVMERGER00000000000000F"}
        # work#2122: the earlier lap's verdict — it drives the entry
        # INTO the closing pass's worklist (the queue decorates off the
        # run's latest claim), while the door refuses on the ACTIVE
        # claim run (01RECLAIMED…: verdict-none).
        {runId: "01MERGEDOLD00000000000000J", field: "closable", verdict: "enabled", byRun: "01PREVMERGER00000000000000F"}
        # work#1968: the blocked review's verdict — written by an
        # adjudicator run (the close door's provenance check).
        {runId: "01VERIFIEDRUN00000000000F", field: "merge", verdict: "verified", byRun: $ADJUDICATOR_RUN}
    ],
    observations: [],
    radius: {
        "denkhaus/work#2": [{itemKey: "denkhaus/work#4", title: "The open blocker", state: "open"}]
    },
    # work#2022: the proof record — the answer channel carries the
    # bench pass (the fabro-test PR record).
    comments: {
        "denkhaus/work#7": [{author: "the-operator", body: "the bench half is on record: full workbench pass green — fabro-test PR #4243 (probe-48 re-contract)", createdAt: "2026-12-08T10:00:00Z"}]
    },
    merges: [],
}

# --- The closing drive (engine-mode argv; the harness drive carries
# the shim env and the run id).
let closing = (drive ($SCRIPTS_DIR | path join "closing-pass.nu") $state [] $ADJUDICATOR_RUN)
if $closing.exit_code != 0 {
    fail $"the closing pass must exit 0: ($closing.stderr | str substring 0..300)"
}
if not ($closing.stdout | str contains '"Closing pass done"') {
    fail $"the pass must route Closing pass done: ($closing.stdout | str substring 0..300)"
}

# The landed item closed; the waiter stayed open; the closed item's
# refusal counted as already-closed.
let after = (open --raw $state | from json)
let item = {|key| $after.items | where {|it| $it.itemKey == $key} | get -o 0 }
if (do $item "denkhaus/work#1").state != "closed" {
    fail $"the empty-radius item must land: ($after.items | to json -r)"
}
if (do $item "denkhaus/work#2").state != "open" {
    fail $"the open-radius item must wait for the next pass: ($after.items | to json -r)"
}
# work#1968: the verified park's item closes on the second worklist.
if (do $item "denkhaus/work#5").state != "closed" {
    fail $"the verified park's item must land through the close door: ($after.items | to json -r)"
}
# work#2022: the RED-first pin. The bench-proof waiter (closes-when
# names a full workbench pass, no proof recorded on the item) stays
# OPEN — the merged PR is never that proof; the proof-recorded twin
# closes normally.
if (do $item "denkhaus/work#6").state != "open" {
    fail $"the bench-proof waiter must stay open until the proof is on record \(work#2022\): ($after.items | to json -r)"
}
if (do $item "denkhaus/work#7").state != "closed" {
    fail $"the proof-recorded item must land: ($after.items | to json -r)"
}
# work#2122: the re-claimed landing stays OPEN — the door refused the
# close (the active claim run carries no closable verdict), the entry
# deferred, and the stage still succeeded.
if (do $item "denkhaus/work#8").state != "open" {
    fail $"the re-claimed item must defer behind the door's refusal \(work#2122\): ($after.items | to json -r)"
}
# work#1450 + work#2022 + work#2144: the admission pre-check runs FIRST,
# so only admitted entries get the body read (the proof guard): the
# already-closed #3 (no live claim) and the re-claimed #8 (live claim on
# a verdict-less run) are filtered before any per-item read. The proof
# waiter gets a comments read and NO radius read (the proof deferral runs
# first), and every entry that passes both guards gets one radius
# pre-check.
let show_log = ($after | get -o log | default [] | where {|l| ($l.argv | str join ' ') =~ ' show '})
if ($show_log | length) != 5 {
    fail $"only admitted entries get the body read \(work#2144 filters #3 and #8 out first\): ($show_log | to json -r)"
}
# work#2144: the live-claims read is ONE batched read per project. The
# shim logs the argv WITHOUT its flags (`work claims` — the subcommand
# is the string's tail), so the match is the bare subcommand token, not
# the space-delimited shape the positionaled doors use.
let claims_log = ($after | get -o log | default [] | where {|l| ($l.argv | str join ' ') =~ 'claims'})
if ($claims_log | length) != 1 {
    fail $"the pass reads the live claims once per project \(work#2144\): ($claims_log | to json -r)"
}
if (($claims_log | where {|l| $l.flags?.project? != "fabro"} | length) != 0) {
    fail $"the claims read must carry the entry's project: ($claims_log | to json -r)"
}
let comments_log = ($after | get -o log | default [] | where {|l| ($l.argv | str join ' ') =~ ' comments '})
if ($comments_log | length) != 2 {
    fail $"exactly the proof-clause entries read the comments channel: ($comments_log | to json -r)"
}
if (($comments_log | where {|l| ($l.argv | str join ' ') =~ 'work#6'}) | length) != 1 {
    fail $"the proof waiter's comments read must happen: ($comments_log | to json -r)"
}
let radius_log = ($after | get -o log | default [] | where {|l| ($l.argv | str join ' ') =~ 'radius'})
if ($radius_log | length) != 4 {
    fail $"only the admitted, proof-cleared entries get the radius pre-check read \(work#2144\): ($radius_log | to json -r)"
}
if (($radius_log | where {|l| $l.flags?.project? != "fabro"} | length) != 0) {
    fail $"the radius read must carry the entry's project: ($radius_log | to json -r)"
}
let close_log = ($after | get -o log | default [] | where {|l| ($l.argv | str join ' ') =~ 'close'})
if ($close_log | length) != 3 {
    fail $"only the admitted, proof-cleared, empty-radius entries reach the close door \(work#2144 filters the futile attempts out\): ($close_log | to json -r)"
}
# work#2144: the re-claimed entry NEVER reaches the door — the live
# claim (01RECLAIMED…, verdict-none) fails the admission pre-check, so
# no close call, no churn; the #2122 backstop stays for the door-only
# provenance class.
let reclaimed_close = ($close_log | where {|l| ($l.argv | str join ' ') =~ 'work#8'})
if ($reclaimed_close | length) != 0 {
    fail $"the re-claimed entry must be filtered before the door \(work#2144\): ($close_log | to json -r)"
}
# work#2144: the already-closed entry never reaches the door either —
# no live claim, the filter answers already-closed without the attempt.
if (($close_log | where {|l| ($l.argv | str join ' ') =~ 'work#3'}) | length) != 0 {
    fail $"the already-closed entry must be filtered before the door \(work#2144\): ($close_log | to json -r)"
}
# The verified close names its arm (the tracker comment is the record).
let verified_close = ($close_log | where {|l| ($l.argv | str join ' ') =~ 'work#5'})
if ($verified_close | length) != 1 or not (($verified_close.0.flags?.reason? | default '') | str contains 'merge=verified') {
    fail $"the verified close carries its citation: ($verified_close | to json -r)"
}
# The verdict-flipped reads: both worklists, each with its own filter.
let queue_log = ($after | get -o log | default [] | where {|l| (($l.argv | get -o 0 | default '') == 'run') and (($l.argv | get -o 1 | default '') == 'queue')})
if ($queue_log | length) != 2 {
    fail $"the pass reads both worklists: ($queue_log | to json -r)"
}
let verified_read = ($queue_log | where {|l| ($l.flags?.field? | default '') == 'merge'})
if ($verified_read | length) != 1 or ($verified_read.0.flags?.verdict? | default '') != 'verified' {
    fail $"the second worklist reads merge=verified: ($verified_read | to json -r)"
}
if (($close_log | where {|l| $l.flags?.project? != "fabro"} | length) != 0) {
    fail $"the close must carry the entry's project: ($close_log | to json -r)"
}
# The radius waiter never reaches the close door (the churn is dead).
if (($close_log | where {|l| ($l.argv | str join ' ') =~ 'work#2'}) | length) != 0 {
    fail "the radius waiter got a close call — the pre-check did not defer it"
}
# The envelope reports the deferral (the observable the engine carries).
let envelope = ($closing.stdout | lines | where {|l| ($l | str contains 'preferred_next_label')} | last | from json)
let closing_rec = ($envelope | get context_updates | get -o 'output.closing')
if ($closing_rec | get -o radius_deferred | default []) != ["denkhaus/work#2"] {
    fail $"the envelope must defer the waiter: ($closing_rec | to json -r)"
}
# work#2022: the outstanding proof is NAMED, never silently deferred.
let pending = ($closing_rec | get -o proof_pending | default ['sentinel'])
if ($pending | length) != 1 or (($pending | get -o 0 | default {}) | get -o item | default '') != "denkhaus/work#6" {
    fail $"the envelope must name the bench-proof waiter's outstanding clause: ($closing_rec | to json -r)"
}
if not ((($pending | get -o 0 | default {}) | get -o proof | default '') | str contains 'workbench pass') {
    fail $"the named proof must quote the outstanding clause: ($closing_rec | to json -r)"
}
if ($closing_rec | get -o radius_open | default ['sentinel']) != [] {
    fail $"the race-fallback list must stay empty here: ($closing_rec | to json -r)"
}
# work#2122/#2144: the filtered entry is named in the envelope — the
# deferred verdict is the observable the next pass retries.
if ($closing_rec | get -o verdict_pending | default ['sentinel']) != ["denkhaus/work#8"] {
    fail $"the envelope must defer the re-claimed entry \(work#2122/#2144\): ($closing_rec | to json -r)"
}
# work#2144: the claim-less entry answers already-closed WITHOUT the
# door attempt — the envelope names it the door's [close_no_live_claim]
# arm would have.
if ($closing_rec | get -o already_closed | default ['sentinel']) != ["denkhaus/work#3"] {
    fail $"the envelope must name the claim-less entry already-closed \(work#2144\): ($closing_rec | to json -r)"
}

# --- work#2022: the pure helpers, unit-pinned (RED-first at the guard's
# own logic — bench, deploy-window and live-proof clauses name external
# proofs; plain closes-when clauses never do; the token joins the
# answer channel).
use closing-pass.nu [closes-when-external-proof, proof-on-record?]

let bench_clause = (closes-when-external-proof $BENCH_CLOSES_WHEN)
if ($bench_clause | get -o token | default '') == '' {
    fail $"the workbench clause must name an external proof: ($bench_clause | to json -r)"
}
if not (($bench_clause | get -o clause | default '') | str contains 'workbench pass') {
    fail $"the matched clause must be the closes-when line: ($bench_clause | to json -r)"
}
let deploy_clause = (closes-when-external-proof "## Closes when

The deploy window completes with zero errors.")
if (($deploy_clause | get -o token | default '') != 'deploy window') {
    fail $"a deploy-window clause names the external proof: ($deploy_clause | to json -r)"
}
let live_clause = (closes-when-external-proof "## Closes when

A live proof on the production feed confirms the fix.")
if (($live_clause | get -o token | default '') != 'live proof') {
    fail $"a live-proof clause names the external proof: ($live_clause | to json -r)"
}
if (closes-when-external-proof "## Closes when

The -n flag rejects 0 and negatives; the tests pin it.") != null {
    fail "a plain closes-when clause must never defer a close"
}
if (closes-when-external-proof "no closes-when section at all") != null {
    fail "a body without a closes-when section must never defer a close"
}
if not (proof-on-record? $bench_clause.token [{author: "the-operator", body: "full workbench pass green — fabro-test PR #4243"}]) {
    fail "a comment carrying the proof's token records the proof"
}
if (proof-on-record? $bench_clause.token [{author: "the-operator", body: "the merge landed"}]) {
    fail "a comment without the proof's token records nothing"
}

# --- work#2155: the finished parks on the merge = verified worklist.
# The blocked review settled a BLOCKED run (blocked(parked), its worker
# concluded, the park holding the claim) merge=verified. The queue now
# lists it, the work#2144 pre-check admits it (its live claim run IS on
# a satisfying worklist), the item closes — and the park RESOLVES off
# the blocked column in the same sweep: the close landed the claim, so
# nothing holds the run and no claims-ledger walk would ever name it.
# The second park's item is already closed with no live claim: the
# pre-check answers already-closed and the run resolves alike. A
# TERMINAL verified run never reaches the resolve door.
let park_state = (mktemp -t closing-pass-park.XXXXXX.json)
write-shim-state $park_state {
    items: [
        {itemKey: "denkhaus/work#9", title: "The verified park's item", body: "the item body", state: "open", labels: []}
        {itemKey: "denkhaus/work#10", title: "Closed under a verified park", body: "the item body", state: "closed", labels: []}
    ],
    claims: [
        {claimId: "c2155a", itemKey: "denkhaus/work#9", runId: "01BLOCKEDVERIFIED00000000", lane: "develop", state: "granted", projectId: "fabro"}
    ],
    nextKey: 9200, log: [],
    runs: [
        {runId: "01BLOCKEDVERIFIED00000000", workflowSlug: "develop", status: "blocked", blockedReason: "parked", title: "the verified blocked park", pullRequest: null, claimedItem: "denkhaus/work#9", project: "fabro"}
        {runId: "01BLOCKEDCLOSED0000000000", workflowSlug: "develop", status: "blocked", blockedReason: "parked", title: "the verified park on a closed item", pullRequest: null, claimedItem: "denkhaus/work#10", project: "fabro"}
    ],
    marks: [],
    observations: [],
    radius: {},
    comments: {},
    merges: [],
}
# work#2165: the verdict travels the DOOR, not the fixture — the agent
# pass's settle choice (merge=verified, never a repeated parked) is
# written through the verdict door exactly as fabro_run_mark does, with
# the agent run as the writer (the provenance the close door vouches
# through), and the pass reads it off the worklist afterward.
let park_settle = (do {
    with-env (shim-env $SHIM $park_state) {
        with-env {FABRO_RUN_ID: $ADJUDICATOR_RUN} {
            ^nu $SHIM run mark "01BLOCKEDVERIFIED00000000" merge=verified --server "http://127.0.0.1:1"
            ^nu $SHIM run mark "01BLOCKEDCLOSED0000000000" merge=verified --server "http://127.0.0.1:1"
        }
    }
} | complete)
if $park_settle.exit_code != 0 {
    fail $"the agent settle marks must record through the verdict door: ($park_settle.stderr | str substring 0..300)"
}
let park_marks = ((open --raw $park_state | from json | get -o marks | default []) | where {|m| $m.field == "merge" and $m.verdict == "verified" })
if ($park_marks | length) != 2 or (($park_marks | where {|m| $m.byRun == $ADJUDICATOR_RUN }) | length) != 2 {
    fail $"both settles carry the agent run as the writer: ($park_marks | to json -r)"
}
let park = (drive-envelope ($SCRIPTS_DIR | path join "closing-pass.nu") $park_state [] $ADJUDICATOR_RUN)
if $park.exit_code != 0 {
    fail $"the park closing pass must exit 0: ($park.stderr | str substring 0..300)"
}
let park_closing = ($park.envelope | get -o context_updates | default {} | get -o "output.closing" | default null)
if $park_closing == null {
    fail $"the park pass must carry output.closing: ($park.envelope | to json -r)"
}
if ($park_closing | get -o landed | default []) != ["denkhaus/work#9"] {
    fail $"the verified park's item closes through the door: ($park_closing | to json -r)"
}
if ($park_closing | get -o already_closed | default []) != ["denkhaus/work#10"] {
    fail $"the closed-item park answers already-closed without the attempt: ($park_closing | to json -r)"
}
let resolved = ($park_closing | get -o resolved_parks | default [] | sort)
if $resolved != ["01BLOCKEDCLOSED0000000000", "01BLOCKEDVERIFIED00000000"] {
    fail $"both finished parks resolve off the blocked column: ($park_closing | to json -r)"
}
let park_after = (open --raw $park_state | from json)
let park_statuses = ($park_after | get -o runs | default [] | where {|r| $r.runId in ["01BLOCKEDCLOSED0000000000" "01BLOCKEDVERIFIED00000000"]} | get status | uniq)
if ($park_statuses | length) != 1 or (($park_statuses.0 | str starts-with "blocked")) {
    fail $"the resolved parks are no longer blocked: ($park_statuses | to json -r)"
}
# The verify→close→resolve chain leaves no live claim on the closed
# item: the close landed it.
let park_item = ($park_after | get -o items | default [] | where {|it| $it.itemKey == "denkhaus/work#9"} | get -o 0 | default {})
if ($park_item | get -o state | default '') != "closed" {
    fail "the verified park's item is closed on the verdict"
}
# The resolve door is driven exactly once per finished park.
let resolve_log = ($park_after | get -o log | default [] | where {|l| (($l.argv | get -o 0 | default '') == 'run') and (($l.argv | get -o 1 | default '') == 'resolve') })
if (($resolve_log | length) != 2) or (($resolve_log | get -o argv | each {|a| $a | get -o 2 } | sort) != ["01BLOCKEDCLOSED0000000000" "01BLOCKEDVERIFIED00000000"]) {
    fail $"each finished park drives the run-resolve door once: ($resolve_log | to json -r)"
}
# The main fixture above resolved nothing: its verified run (#5) is
# TERMINAL — the resolve arm is the finished parks' alone.
rm -f $park_state

# --- Negative arm: a missing FABRO_SERVER is refused loudly.
refuses-missing-server ($SCRIPTS_DIR | path join "closing-pass.nu") $state

# --- The real-parser argv pin: the verdict-flipped queue read and the
# work close grammar against the REAL binary on a dead server.
let dead = "http://127.0.0.1:1"
pin-argvs $dead [
    [run queue --field closable --verdict enabled --workflow develop --json --server $dead]
    [run queue --field merge --verdict verified --workflow develop --json --server $dead]
    # work#2155: the park resolve arm's door.
    [run resolve "01M5844J1FDD" --server $dead --json]
    [work --server $dead radius --project fabro "denkhaus/work#1" --json]
    [work --server $dead close --project fabro "denkhaus/work#1" --reason "landed via merger"]
    # work#2022: the proof guard's two doors.
    [work --server $dead show --project fabro "denkhaus/work#1" --json]
    [work --server $dead comments --project fabro "denkhaus/work#1" --json]
    # work#2144: the admission pre-check's live-claims door.
    [work --server $dead claims --project fabro --json]
]

rm -f $state
end-fail-gate
print "adjudicator-closing-pass-smoke: ok — verdict-flipped reads (closable=enabled and merge=verified, work#1968), radius pre-check defers the waiter (no close call), empty-radius lands, admission pre-check filters the claim-less and re-claimed entries before any door call (work#2144), the #2122 refusal backstop stays for the door-only provenance class, entry project on every door, closes-when proof guard defers the bench waiter with the clause NAMED and the proof-recorded twin lands (work#2022), verified finished parks close their item and resolve off the blocked column (work#2155) with the verdict written through the door (work#2165), argv grammar"

# Sourcing closing-pass.nu imports its `def main`; nu auto-invokes it
# after the top level runs — exit explicitly so the smoke never reaches
# it.
exit 0
