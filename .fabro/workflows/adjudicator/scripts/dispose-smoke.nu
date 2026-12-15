#!/usr/bin/env nu
# Smoke test for the adjudicator dispose stage (denkhaus/work#2176,
# ADR-0061 decision 5): drives dispose.nu end to end through the channel
# shim — the stage reads the adjudicate pass's RECOMMENDATION on stdin
# (the engine's stdin_source="context.output.recommendation"), validates
# STRUCTURE and CONSISTENCY by rule (never re-judging content), marks
# the proposed verdict on pass through the verdict door, and routes a
# failed proposal to the operator disposition — NO mark, NO retry — with
# the validation failure recorded as the reason. No live server: the
# shim fakes every door.
#
# The rule table (each arm pins one rule):
#   recommendation-present        the record parses and names its target
#   verdict-in-grammar            the proposal is one of the door's verdicts
#   criteria-cited                the proposal cites what it checked
#   verified-requires-tree-checks the already-landed tree evidence rides the proposal
#   verified-requires-landed-note the target carries the already-landed note
#                                 OR the lap records the landed-evidence note
#                                 for the item (work#2213) OR the lap records
#                                 the blob-review-evidence note for the item
#                                 (the PR-less blob-only class) OR the target
#                                 carries the planner's verification-only note
#                                 (work#2163 — the criteria-met record the
#                                 blocked review judged)
#   verified-refuses-merged-pr    the fold says landed work exists (merged PR)
#   refused-requires-review-evidence the refusal names evidence beyond the packet
#   parked-requires-fork-note     the lap's parked-fork note is present
#   enabled-requires-pull-request the with-PR verdict grammar
#   landed-note-refuses-enabled   the class table parks landed work, never enables
# plus the door contract: a `verdict_settled` refusal is the benign
# settled-skip (one mark attempt, no disposition note, no loop), and a
# hard door failure fails the stage (the engine retries).

const SCRIPTS_DIR = (path self | path dirname)

use ../../../scripts/lib/smoke_harness.nu [
    start-fail-log, fail, end-fail-gate, write-shim-state, drive,
    drive-envelope, refuses-missing-server, shim-env, SHIM
]
load-env {SMOKE_FAIL_LOG: (start-fail-log 'adjudicator-dispose-smoke')}

# The dispose stage's OWN run (the lap — FABRO_RUN_ID). Notes ride it.
const LAP_RUN = "01ADJDSP0SE00000000000000A"

# The target runs (ULID-shaped: 26 chars, Crockford base32 — no I/L/O/U).
const RUN_ENABLED = "01GRANTED00000000000000001"
const RUN_NOCRIT = "01XCRTRNAA0000000000000002"
const RUN_BADGRAM = "01GRAMMARS0000000000000003"
const RUN_VERIFY = "01VRFYGRNA0000000000000004"
const RUN_MERGED = "01MERGED110000000000000005"
const RUN_REFUSED = "01REFSED110000000000000006"
const RUN_NOPR = "01N0PRRN110000000000000007"
const RUN_LANDED = "01GRTNDED10000000000000008"
const RUN_PARKED = "01PARKED110000000000000009"
const RUN_SETTLED = "01STTGRN11000000000000000A"
const RUN_HARD = "01HARDF00D000000000000000B"

# The recommendation record the engine feeds dispose on stdin.
def rec [run: string, verdict: string, criteria: any, tree_checks: any]: nothing -> string {
    {
        run: $run,
        verdict: $verdict,
        why: "the judged rationale for the proposed verdict",
        criteria: $criteria,
        tree_checks: $tree_checks,
    } | to json --raw
}

def good-criteria []: nothing -> list<any> {
    [{claim: "the painpoint's defect is absent on the patch", source: "painpoint fact=patch-visibility"}, {claim: "src/lib.rs carries the behavior", source: "tree grep src/lib.rs"}]
}

# A terminal develop run in the shim state; pullRequest models the
# queue decoration's pull_request surface (absent = no PR).
def run-entry [run: string, pr: any]: nothing -> any {
    {runId: $run, workflowSlug: "develop", status: "succeeded", pullRequest: $pr}
}

# The observations list entries the shim serves back.
def note [run: string, seq: int, text: string]: nothing -> any {
    {runId: $run, seq: $seq, category: "note", text: $text}
}

# The base state: the lap run plus one target run. Arms add what their
# rule needs (observations, PRs, markFail).
def base-state [targets: list<any>, observations: list<any>]: nothing -> record {
    let runs = [[runId, workflowSlug, status]; [$LAP_RUN, "adjudicator", "running"]] ++ $targets
    {
        items: [], claims: [], nextKey: 9501, log: [],
        runs: $runs,
        observations: $observations,
    }
}

# Assert the common disposition shape of a FAILED validation: green
# exit, the Disposed-next route, NO mark on the target, and the
# dispose-refused reason note on the lap.
def assert-dispositioned [arm: string, drive_res: any, state: string, target: string, rule: string]: nothing -> nothing {
    if $drive_res.exit_code != 0 {
        fail $"($arm): a failed proposal must route to the operator disposition, never fail the stage: ($drive_res.stderr | str substring 0..300)"
    }
    if ($drive_res.envelope | get -o preferred_next_label) != "Disposed, next" {
        fail $"($arm): the consumed packet routes to the settle filter: ($drive_res.envelope | get -o preferred_next_label)"
    }
    let after = (open --raw $state | from json)
    let marks = ($after | get -o marks | default [] | where {|m| $m.runId == $target})
    if ($marks | is-not-empty) {
        fail $"($arm): a failed validation NEVER marks — the dispose stage wrote \($marks | to json -r\)"
    }
    let notes = ($after | get -o observations | default [] | where {|o|
        $o.runId == $LAP_RUN and ($o.text | str starts-with $"dispose-refused: ($target)")
    })
    if ($notes | length) != 1 {
        fail $"($arm): exactly one disposition reason note must record the failure \($rule\): ($after | get -o observations | default [] | to json -r | str substring 0..400)"
    }
    if not (($notes | get 0 | get text) | str contains $rule) {
        fail $"($arm): the reason note names the failed rule \($rule\): ($notes | get 0 | get text)"
    }
}

# --- Arm 0: the missing-server refusal stays loud (the fact failure
# discipline's outermost half).
refuses-missing-server ($SCRIPTS_DIR | path join "dispose.nu") (mktemp -t adjudicator-dispose.XXXXXX.json) [] $"{}\n"

# --- Arm 1: a missing FABRO_RUN_ID fails the stage — every dispose
# write (the verdict rationale, the disposition reason) rides the lap.
let no_run = (drive ($SCRIPTS_DIR | path join "dispose.nu") (mktemp -t adjudicator-dispose.XXXXXX.json) [] '' (rec $RUN_ENABLED "enabled" (good-criteria) []) )
if $no_run.exit_code == 0 {
    fail "the dispose stage must fail loudly without FABRO_RUN_ID — its writes ride the lap"
}

# --- Arm 2: EMPTY stdin is the transport failure, not a rule failure —
# the engine's stdin_source must feed the recommendation (exit 1, the
# engine retries; the settle stage's missing-stdin arm is the precedent).
# The refusal names the FLAT-key contract — the wiring class run
# 01M9NY44G8R0QVV357Y5GYXEFM exposed (the agent taught its proposal as a
# nested `output` object and the flat key resolved to nothing).
let empty = (drive ($SCRIPTS_DIR | path join "dispose.nu") (mktemp -t adjudicator-dispose.XXXXXX.json) [] $LAP_RUN "\n")
if $empty.exit_code == 0 {
    fail "an absent recommendation is a transport failure — the engine must retry, the stage must exit 1"
}
if not (($empty.stderr | str contains "output.recommendation")) or not (($empty.stderr | str contains "FLAT")) {
    fail $"the missing-stdin refusal names the flat-key contract \(the wiring class\): ($empty.stderr | str substring 0..300)"
}

# --- Arm 3 (rule: recommendation-present): a malformed recommendation
# dispositions — NO mark, the reason note records the structural
# failure. The note carries no ULID (the record named no run), so the
# settle filter keeps serving the packet and the loop's no-progress
# guard bounds it.
let malformed_state = (mktemp -t adjudicator-dispose-malformed.XXXXXX.json)
write-shim-state $malformed_state (base-state [(run-entry $RUN_ENABLED {state: "open"})] [])
let malformed = (drive-envelope ($SCRIPTS_DIR | path join "dispose.nu") $malformed_state [] $LAP_RUN "this is not the recommendation record\n")
if $malformed.exit_code != 0 {
    fail $"malformed recommendation: a failed proposal must route to the operator disposition, never fail the stage: ($malformed.stderr | str substring 0..300)"
}
if ($malformed.envelope | get -o preferred_next_label) != "Disposed, next" {
    fail $"malformed recommendation: the consumed packet routes to the settle filter: ($malformed.envelope | get -o preferred_next_label)"
}
let malformed_after = (open --raw $malformed_state | from json)
if (($malformed_after | get -o marks | default [] | where {|m| $m.runId == $RUN_ENABLED}) | is-not-empty) {
    fail "malformed recommendation: a failed validation NEVER marks"
}
# The record named no run: the disposition rides the unknown target,
# the note carries no ULID, the settle filter keeps serving the packet.
let unknown_notes = ($malformed_after | get -o observations | default [] | where {|o|
    $o.runId == $LAP_RUN and ($o.text | str starts-with "dispose-refused: unknown — recommendation-present")
})
if ($unknown_notes | length) != 1 {
    fail $"malformed recommendation: the unknown-target disposition names the structural rule: ($malformed_after | get -o observations | default [] | to json -r | str substring 0..400)"
}

# --- Arm 4 (rule: criteria-cited — the red-first arm): a proposal
# missing its evidence criteria routes to the operator disposition
# instead of a mark.
let nocrit_state = (mktemp -t adjudicator-dispose-nocrit.XXXXXX.json)
write-shim-state $nocrit_state (base-state [(run-entry $RUN_NOCRIT {state: "open"})] [])
let nocrit = (drive-envelope ($SCRIPTS_DIR | path join "dispose.nu") $nocrit_state [] $LAP_RUN (rec $RUN_NOCRIT "enabled" [] []))
assert-dispositioned "criteria missing" $nocrit $nocrit_state $RUN_NOCRIT "criteria-cited"

# --- Arm 5 (rule: verdict-in-grammar): the proposal names one of the
# door's verdicts or nothing writes.
let bgram_state = (mktemp -t adjudicator-dispose-bgram.XXXXXX.json)
write-shim-state $bgram_state (base-state [(run-entry $RUN_BADGRAM {state: "open"})] [])
let bgram = (drive-envelope ($SCRIPTS_DIR | path join "dispose.nu") $bgram_state [] $LAP_RUN (rec $RUN_BADGRAM "mergeable" (good-criteria) []))
assert-dispositioned "verdict out of grammar" $bgram $bgram_state $RUN_BADGRAM "verdict-in-grammar"

# --- Arm 6 (the pass path): a valid enabled proposal marks exactly
# once, carries the rationale onto the verdict-note channel, and routes
# the consumed packet onward.
let enabled_state = (mktemp -t adjudicator-dispose-enabled.XXXXXX.json)
write-shim-state $enabled_state (base-state [(run-entry $RUN_ENABLED {state: "open"})] [])
let enabled = (drive-envelope ($SCRIPTS_DIR | path join "dispose.nu") $enabled_state [] $LAP_RUN (rec $RUN_ENABLED "enabled" (good-criteria) []))
if $enabled.exit_code != 0 {
    fail $"a valid proposal must mark: ($enabled.stderr | str substring 0..300)"
}
if ($enabled.envelope | get -o preferred_next_label) != "Disposed, next" {
    fail $"a marked packet routes to the settle filter: ($enabled.envelope | get -o preferred_next_label)"
}
let enabled_marks = ((open --raw $enabled_state | from json) | get -o marks | default [] | where {|m| $m.runId == $RUN_ENABLED})
if ($enabled_marks | length) != 1 {
    fail $"exactly one verdict per proposal — the dispose stage marks once: ($enabled_marks | to json -r)"
}
if ($enabled_marks | get 0 | get verdict) != "enabled" {
    fail $"the proposed verdict is the written verdict: ($enabled_marks | to json -r)"
}
# The wiring proof line: the parsed target echoed BEFORE any door write —
# the line the incident run's lap never printed (the proposal never
# arrived). The echo carries the target and the proposed verdict. A
# second drive against a FRESH state reads the raw stdout (the envelope
# drive drops it) without double-writing the lap's notes.
let echo_state = (mktemp -t adjudicator-dispose-echo.XXXXXX.json)
write-shim-state $echo_state (base-state [(run-entry $RUN_ENABLED {state: "open"})] [])
let echo = (drive ($SCRIPTS_DIR | path join "dispose.nu") $echo_state [] $LAP_RUN (rec $RUN_ENABLED "enabled" (good-criteria) []))
if not (($echo.stdout | str contains $"recommendation for ($RUN_ENABLED) — proposed enabled")) {
    fail $"the parsed proposal echoes for the timeline \(the wiring proof\): ($echo.stdout | str substring 0..300)"
}
let verdict_notes = ((open --raw $enabled_state | from json) | get -o observations | default [] | where {|o|
    $o.runId == $LAP_RUN and ($o.text | str starts-with $"verdict: ($RUN_ENABLED) merge=enabled — ")
})
if ($verdict_notes | length) != 1 {
    fail $"the mark carries the proposal's rationale onto the verdict-note channel: ($verdict_notes | to json -r)"
}

# --- Arm 7 (rule: enabled-requires-pull-request): the with-PR verdict
# grammar — an enabled proposal on a PR-less target contradicts the
# fold (the merger's door would strand it).
let nopr_state = (mktemp -t adjudicator-dispose-nopr.XXXXXX.json)
write-shim-state $nopr_state (base-state [(run-entry $RUN_NOPR null)] [])
let nopr = (drive-envelope ($SCRIPTS_DIR | path join "dispose.nu") $nopr_state [] $LAP_RUN (rec $RUN_NOPR "enabled" (good-criteria) []))
assert-dispositioned "enabled without a pull request" $nopr $nopr_state $RUN_NOPR "enabled-requires-pull-request"

# --- Arm 7b (the enabled arms are UNCHANGED by the blob class): a lap
# carrying the blob-review-evidence note for the item never substitutes
# the pull request — enabled stays the with-PR verdict, and the lap
# evidence never leaks into the enabled grammar.
let eblob_state = (mktemp -t adjudicator-dispose-eblob.XXXXXX.json)
write-shim-state $eblob_state (base-state [
    {runId: $RUN_NOPR, workflowSlug: "develop", status: "succeeded", pullRequest: null, claimedItem: "denkhaus/work#31", project: "fabro"}
] [
    (note $LAP_RUN 1 "fact=blob-review-evidence denkhaus/work#31 — patch pulled through the checkpoint blob pages; per criterion: c1 PASS (blob); residual: none")
])
let eblob = (drive-envelope ($SCRIPTS_DIR | path join "dispose.nu") $eblob_state [] $LAP_RUN (rec $RUN_NOPR "enabled" (good-criteria) []))
assert-dispositioned "enabled with lap blob evidence but no PR" $eblob $eblob_state $RUN_NOPR "enabled-requires-pull-request"

# --- Arm 8 (rule: landed-note-refuses-enabled): the class table parks
# landed work — an enabled proposal on an already-landed target is the
# fold contradiction.
let landed_state = (mktemp -t adjudicator-dispose-landed.XXXXXX.json)
write-shim-state $landed_state (base-state [(run-entry $RUN_LANDED {state: "open"})] [
    (note $RUN_LANDED 1 "already landed: denkhaus/work#30 — fix in 0a07bacd9; per criterion: c1 PASS; residual: none")
])
let landed = (drive-envelope ($SCRIPTS_DIR | path join "dispose.nu") $landed_state [] $LAP_RUN (rec $RUN_LANDED "enabled" (good-criteria) []))
assert-dispositioned "enabled on landed work" $landed $landed_state $RUN_LANDED "landed-note-refuses-enabled"

# --- Arm 9 (rule: verified-requires-tree-checks): the verified
# proposal carries the per-criterion tree evidence it already gathered.
let vnotree_state = (mktemp -t adjudicator-dispose-vnotree.XXXXXX.json)
write-shim-state $vnotree_state (base-state [(run-entry $RUN_VERIFY {state: "open"})] [
    (note $RUN_VERIFY 1 "already landed: denkhaus/work#31 — fix in 0b07bacd9; per criterion: c1 PASS; residual: none")
])
let vnotree = (drive-envelope ($SCRIPTS_DIR | path join "dispose.nu") $vnotree_state [] $LAP_RUN (rec $RUN_VERIFY "verified" (good-criteria) []))
assert-dispositioned "verified without tree checks" $vnotree $vnotree_state $RUN_VERIFY "verified-requires-tree-checks"

# --- Arm 10 (rule: verified-requires-landed-note): verified is the
# already-landed class only — without the class marker on the target
# the proposal contradicts the fold.
let vonote_state = (mktemp -t adjudicator-dispose-vonote.XXXXXX.json)
write-shim-state $vonote_state (base-state [(run-entry $RUN_VERIFY {state: "open"})] [])
let vonote = (drive-envelope ($SCRIPTS_DIR | path join "dispose.nu") $vonote_state [] $LAP_RUN (rec $RUN_VERIFY "verified" (good-criteria) ["c1 PASS at src/lib.rs (commit 0b07bacd9)"]))
assert-dispositioned "verified without the landed note" $vonote $vonote_state $RUN_VERIFY "verified-requires-landed-note"

# --- Arm 10b (work#2213, the in-lap evidence pass path): verified is
# admissible when the LAP's own observations carry the landed evidence
# for the packet's item — the tree check's landed-evidence note — even
# with NO planner note on the target (the 01M9KB2306 shape, the park
# that could never settle through the line before).
const RUN_INLAP = "01EVDGRABX0000000000000001"
# The blob-evidence arms (the PR-less blob-only class): the patch
# exists ONLY as checkpoint blobs — no commit, no pull request.
const RUN_BLOB = "01BBEVDTX00000000000000003"
const RUN_BLOBOTHER = "01BBEVDTY00000000000000004"
let inlap_state = (mktemp -t adjudicator-dispose-inlap.XXXXXX.json)
write-shim-state $inlap_state (base-state [
    {runId: $RUN_INLAP, workflowSlug: "develop", status: "succeeded", pullRequest: {state: "open"}, claimedItem: "denkhaus/work#31", project: "fabro"}
] [
    (note $LAP_RUN 1 "landed-evidence: denkhaus/work#31 — fix in d371e0c55 via PR #936; per criterion: c1 PASS at src/lib.rs, c2 PASS at tests/lib_rs; residual: none")
])
let inlap = (drive-envelope ($SCRIPTS_DIR | path join "dispose.nu") $inlap_state [] $LAP_RUN (rec $RUN_INLAP "verified" (good-criteria) ["c1 PASS at src/lib.rs (commit d371e0c55)"]))
if $inlap.exit_code != 0 {
    fail $"the in-lap evidence verified flow must mark: ($inlap.stderr | str substring 0..300)"
}
if ($inlap.envelope | get -o preferred_next_label) != "Disposed, next" {
    fail $"the accepted proposal routes to the settle filter: ($inlap.envelope | get -o preferred_next_label)"
}
let inlap_marks = ((open --raw $inlap_state | from json) | get -o marks | default [] | where {|m| $m.runId == $RUN_INLAP})
if ($inlap_marks | length) != 1 or ($inlap_marks | get 0 | get verdict) != "verified" {
    fail $"the in-lap evidence accepts the verified verdict: ($inlap_marks | to json -r)"
}

# --- Arm 10c (work#2213, the item-reference join): a landed-evidence
# note for ANOTHER item never verifies this packet — the work#2165
# protection holds: the evidence must be recorded AND name the packet's
# item; otherwise the refusal is the disposition.
const RUN_MISREF = "01WR0NG1TX0000000000000002"
let misref_state = (mktemp -t adjudicator-dispose-misref.XXXXXX.json)
write-shim-state $misref_state (base-state [
    {runId: $RUN_MISREF, workflowSlug: "develop", status: "succeeded", pullRequest: {state: "open"}, claimedItem: "denkhaus/work#31", project: "fabro"}
] [
    (note $LAP_RUN 1 "landed-evidence: denkhaus/work#99 — fix in d371e0c55 via PR #936; per criterion: c1 PASS; residual: none")
])
let misref = (drive-envelope ($SCRIPTS_DIR | path join "dispose.nu") $misref_state [] $LAP_RUN (rec $RUN_MISREF "verified" (good-criteria) ["c1 PASS at src/lib.rs (commit d371e0c55)"]))
assert-dispositioned "verified on evidence for another item" $misref $misref_state $RUN_MISREF "verified-requires-landed-note"

# --- Arm 10d (the blob-evidence pass path): the PR-less blob-only
# class — the patch exists ONLY as checkpoint blobs (no commit, no PR),
# the agent pulled the full patch through the blob pages and reviewed
# it per criterion, and the lap records the blob-review-evidence note
# for the item. The verified proposal passes WITHOUT any planner note
# and WITHOUT a pull request — the packet cycle this class drains.
let blob_criteria = [{claim: "the patch carries the criterion's behavior", source: "blob pages src/lib.rs"}, {claim: "the painpoint's defect is absent on the patch", source: "painpoint fact=patch-visibility"}]
let blob_state = (mktemp -t adjudicator-dispose-blob.XXXXXX.json)
write-shim-state $blob_state (base-state [
    {runId: $RUN_BLOB, workflowSlug: "develop", status: "succeeded", pullRequest: null, claimedItem: "denkhaus/work#31", project: "fabro"}
] [
    (note $LAP_RUN 1 "fact=blob-review-evidence denkhaus/work#31 — patch pulled through the checkpoint blob pages; per criterion: c1 PASS at src/lib.rs (blob), c2 PASS at tests/lib_rs (blob); residual: none")
])
let blob = (drive-envelope ($SCRIPTS_DIR | path join "dispose.nu") $blob_state [] $LAP_RUN (rec $RUN_BLOB "verified" $blob_criteria ["c1 PASS at src/lib.rs (blob diff)"]))
if $blob.exit_code != 0 {
    fail $"the blob-evidence verified flow must mark: ($blob.stderr | str substring 0..300)"
}
if ($blob.envelope | get -o preferred_next_label) != "Disposed, next" {
    fail $"the blob-accepted proposal routes to the settle filter: ($blob.envelope | get -o preferred_next_label)"
}
let blob_marks = ((open --raw $blob_state | from json) | get -o marks | default [] | where {|m| $m.runId == $RUN_BLOB})
if ($blob_marks | length) != 1 or ($blob_marks | get 0 | get verdict) != "verified" {
    fail $"the blob-review evidence accepts the verified verdict: ($blob_marks | to json -r)"
}

# --- Arm 10e (the blob item-reference join): a blob-review-evidence
# note for ANOTHER item never verifies this packet — the work#2165
# protection holds for the blob spelling exactly as for the tree-check
# spelling.
let blobother_state = (mktemp -t adjudicator-dispose-blobother.XXXXXX.json)
write-shim-state $blobother_state (base-state [
    {runId: $RUN_BLOBOTHER, workflowSlug: "develop", status: "succeeded", pullRequest: null, claimedItem: "denkhaus/work#31", project: "fabro"}
] [
    (note $LAP_RUN 1 "fact=blob-review-evidence denkhaus/work#99 — patch pulled through the checkpoint blob pages; per criterion: c1 PASS (blob); residual: none")
])
let blobother = (drive-envelope ($SCRIPTS_DIR | path join "dispose.nu") $blobother_state [] $LAP_RUN (rec $RUN_BLOBOTHER "verified" (good-criteria) ["c1 PASS at src/lib.rs (blob diff)"]))
assert-dispositioned "verified on blob evidence for another item" $blobother $blobother_state $RUN_BLOBOTHER "verified-requires-landed-note"

# --- Arm 10f (the blob head requirement): prose that merely mentions
# the blob review never satisfies the rule — the deterministic head is
# the trigger, never a narration.
let blobprose_state = (mktemp -t adjudicator-dispose-blobprose.XXXXXX.json)
write-shim-state $blobprose_state (base-state [
    {runId: $RUN_BLOB, workflowSlug: "develop", status: "succeeded", pullRequest: null, claimedItem: "denkhaus/work#31", project: "fabro"}
] [
    (note $LAP_RUN 1 "the agent pulled the checkpoint blob pages for denkhaus/work#31 and reviewed the patch")
])
let blobprose = (drive-envelope ($SCRIPTS_DIR | path join "dispose.nu") $blobprose_state [] $LAP_RUN (rec $RUN_BLOB "verified" (good-criteria) ["c1 PASS at src/lib.rs (blob diff)"]))
assert-dispositioned "verified on blob-review prose without the head" $blobprose $blobprose_state $RUN_BLOB "verified-requires-landed-note"

# --- Arm 10g (work#2163, the verification-only planner-evidence pass
# path): the third planner-evidence source — the target carries the
# planner's criteria-met note (the class the fast path parks), and the
# blocked review's verified proposal with its tree checks marks. The
# verification-only park reaches the verdict-authorized close instead
# of bouncing to the operator disposition.
const RUN_VERIFONLY = "01VER1FY0N000000000000000C"
const VERIF_ONLY_PLANNER_NOTE = 'criteria met, no fix commit: denkhaus/work#31; per criterion: "the pins verify": PASS — test names grep green in the tree (landed in commit 1d26014b5); residual: none'
let verifonly_state = (mktemp -t adjudicator-dispose-verifonly.XXXXXX.json)
write-shim-state $verifonly_state (base-state [
    {runId: $RUN_VERIFONLY, workflowSlug: "develop", status: "succeeded", pullRequest: null, claimedItem: "denkhaus/work#31", project: "fabro"}
] [
    (note $RUN_VERIFONLY 1 $VERIF_ONLY_PLANNER_NOTE)
])
let verifonly = (drive-envelope ($SCRIPTS_DIR | path join "dispose.nu") $verifonly_state [] $LAP_RUN (rec $RUN_VERIFONLY "verified" (good-criteria) ["c1 PASS at src/lib.rs (tree grep)"]))
if $verifonly.exit_code != 0 {
    fail $"the verification-only planner note must accept the verified verdict: ($verifonly.stderr | str substring 0..300)"
}
if ($verifonly.envelope | get -o preferred_next_label) != "Disposed, next" {
    fail $"the verification-only accepted proposal routes to the settle filter: ($verifonly.envelope | get -o preferred_next_label)"
}
let verifonly_marks = ((open --raw $verifonly_state | from json) | get -o marks | default [] | where {|m| $m.runId == $RUN_VERIFONLY})
if ($verifonly_marks | length) != 1 or ($verifonly_marks | get 0 | get verdict) != "verified" {
    fail $"the verification-only note must accept the verified verdict: ($verifonly_marks | to json -r)"
}

# --- Arm 10h (the verification-only prefix discipline): prose that
# merely mentions the criteria-met shape never satisfies the rule — the
# deterministic head is the trigger, never a narration (the work#1419
# discipline mirrored for the work#2163 spelling).
let verifprose_state = (mktemp -t adjudicator-dispose-verifprose.XXXXXX.json)
write-shim-state $verifprose_state (base-state [
    {runId: $RUN_VERIFONLY, workflowSlug: "develop", status: "succeeded", pullRequest: null, claimedItem: "denkhaus/work#31", project: "fabro"}
] [
    (note $RUN_VERIFONLY 1 "the agent asked whether criteria met, no fix commit applies here — it does not, the demand is unmet")
])
let verifprose = (drive-envelope ($SCRIPTS_DIR | path join "dispose.nu") $verifprose_state [] $LAP_RUN (rec $RUN_VERIFONLY "verified" (good-criteria) ["c1 PASS at src/lib.rs (tree grep)"]))
assert-dispositioned "verified on verification-only prose without the head" $verifprose $verifprose_state $RUN_VERIFONLY "verified-requires-landed-note"

# --- Arm 11 (rule: verified-refuses-merged-pr): the fold says landed
# work exists through the merge flow — a merged pull request owns the
# item's close via closable=enabled, never a second verified vouch.
let merged_state = (mktemp -t adjudicator-dispose-merged.XXXXXX.json)
write-shim-state $merged_state (base-state [(run-entry $RUN_MERGED {state: "merged"})] [
    (note $RUN_MERGED 1 "already landed: denkhaus/work#32 — fix in 0c07bacd9; per criterion: c1 PASS; residual: none")
])
let merged = (drive-envelope ($SCRIPTS_DIR | path join "dispose.nu") $merged_state [] $LAP_RUN (rec $RUN_MERGED "verified" (good-criteria) ["c1 PASS at src/lib.rs (commit 0c07bacd9)"]))
assert-dispositioned "verified on a merged pull request" $merged $merged_state $RUN_MERGED "verified-refuses-merged-pr"

# --- Arm 12 (the verified pass path): the canonical already-landed
# flow — landed note on the target, tree checks on the proposal, one
# verified mark, the rationale on the verdict-note channel.
let vok_state = (mktemp -t adjudicator-dispose-vok.XXXXXX.json)
write-shim-state $vok_state (base-state [(run-entry $RUN_VERIFY {state: "open"})] [
    (note $RUN_VERIFY 1 "already landed: denkhaus/work#31 — fix in 0b07bacd9; per criterion: c1 PASS; residual: none")
])
let vok = (drive-envelope ($SCRIPTS_DIR | path join "dispose.nu") $vok_state [] $LAP_RUN (rec $RUN_VERIFY "verified" (good-criteria) ["c1 PASS at src/lib.rs (commit 0b07bacd9)"]))
if $vok.exit_code != 0 {
    fail $"the canonical verified flow must mark: ($vok.stderr | str substring 0..300)"
}
let vok_marks = ((open --raw $vok_state | from json) | get -o marks | default [] | where {|m| $m.runId == $RUN_VERIFY})
if ($vok_marks | length) != 1 or ($vok_marks | get 0 | get verdict) != "verified" {
    fail $"exactly one verified verdict per packet: ($vok_marks | to json -r)"
}

# --- Arm 13 (rule: refused-requires-review-evidence, packet-only arm):
# a refusal whose only evidence is the packet summary is not named
# review evidence.
let pkt_state = (mktemp -t adjudicator-dispose-pkt.XXXXXX.json)
write-shim-state $pkt_state (base-state [(run-entry $RUN_REFUSED {state: "open"})] [])
let pkt = (drive-envelope ($SCRIPTS_DIR | path join "dispose.nu") $pkt_state [] $LAP_RUN (rec $RUN_REFUSED "refused" [{claim: "the packet looked bad", source: "packet"}] []))
assert-dispositioned "refused on packet-only evidence" $pkt $pkt_state $RUN_REFUSED "refused-requires-review-evidence"

# --- Arm 14 (rule: refused-requires-review-evidence, no-PR arm): the
# work#2171 ban — a refusal NEVER reasons from the mere absence of a
# pull request (the mechanical shape belongs to the plane).
let noprr_state = (mktemp -t adjudicator-dispose-noprr.XXXXXX.json)
write-shim-state $noprr_state (base-state [(run-entry $RUN_REFUSED {state: "open"})] [])
let noprr = (drive-envelope ($SCRIPTS_DIR | path join "dispose.nu") $noprr_state [] $LAP_RUN (rec $RUN_REFUSED "refused" [{claim: "the run has no pull request to merge", source: "queue read"}] []))
assert-dispositioned "refused reasoning from the missing PR" $noprr $noprr_state $RUN_REFUSED "refused-requires-review-evidence"

# --- Arm 15 (the refused pass path): named review evidence marks.
let rok_state = (mktemp -t adjudicator-dispose-rok.XXXXXX.json)
write-shim-state $rok_state (base-state [(run-entry $RUN_REFUSED {state: "open"})] [])
let rok = (drive-envelope ($SCRIPTS_DIR | path join "dispose.nu") $rok_state [] $LAP_RUN (rec $RUN_REFUSED "refused" [{claim: "the patch does not carry the claimed demand — the criterion's behavior is absent", source: "painpoint fact=patch-visibility"}] []))
if $rok.exit_code != 0 {
    fail $"a refusal with named review evidence must mark: ($rok.stderr | str substring 0..300)"
}
let rok_marks = ((open --raw $rok_state | from json) | get -o marks | default [] | where {|m| $m.runId == $RUN_REFUSED})
if ($rok_marks | length) != 1 or ($rok_marks | get 0 | get verdict) != "refused" {
    fail $"exactly one refused verdict per packet: ($rok_marks | to json -r)"
}

# --- Arm 15b (the refused arms are UNCHANGED by the blob class): a
# refusal citing the blob review names evidence beyond the packet
# summary (source != packet) and marks — the new landed-evidence
# spelling never disturbs the refusal grammar.
let rblob_state = (mktemp -t adjudicator-dispose-rblob.XXXXXX.json)
write-shim-state $rblob_state (base-state [(run-entry $RUN_REFUSED {state: "open"})] [
    (note $LAP_RUN 1 "fact=blob-review-evidence denkhaus/work#31 — patch pulled through the checkpoint blob pages; per criterion: c1 FAIL (blob); residual: the demand is not delivered")
])
let rblob = (drive-envelope ($SCRIPTS_DIR | path join "dispose.nu") $rblob_state [] $LAP_RUN (rec $RUN_REFUSED "refused" [{claim: "the patch does not carry the claimed demand — the criterion's behavior is absent on the blob diff", source: "blob pages src/lib.rs"}] []))
if $rblob.exit_code != 0 {
    fail $"a refusal with blob-sourced review evidence must mark: ($rblob.stderr | str substring 0..300)"
}
let rblob_marks = ((open --raw $rblob_state | from json) | get -o marks | default [] | where {|m| $m.runId == $RUN_REFUSED})
if ($rblob_marks | length) != 1 or ($rblob_marks | get 0 | get verdict) != "refused" {
    fail $"exactly one refused verdict per packet: ($rblob_marks | to json -r)"
}

# --- Arm 16 (rule: parked-requires-fork-note): the operator question
# must be on the lap before the park writes — the note is the settle
# filter's drop for the parked class.
let pfork_state = (mktemp -t adjudicator-dispose-pfork.XXXXXX.json)
write-shim-state $pfork_state (base-state [(run-entry $RUN_PARKED {state: "open"})] [])
let pfork = (drive-envelope ($SCRIPTS_DIR | path join "dispose.nu") $pfork_state [] $LAP_RUN (rec $RUN_PARKED "parked" (good-criteria) []))
assert-dispositioned "parked without the fork note" $pfork $pfork_state $RUN_PARKED "parked-requires-fork-note"

# --- Arm 17 (the parked pass path): the fork note present, the park
# marks, the verdict note rides.
def park-state []: nothing -> record {
    base-state [(run-entry $RUN_PARKED {state: "open"})] [
        (note $LAP_RUN 1 $"parked-fork: ($RUN_PARKED) the scope call is the operator's: republish or archive?")
    ]
}
let pok_state = (mktemp -t adjudicator-dispose-pok.XXXXXX.json)
write-shim-state $pok_state (park-state)
let pok = (drive-envelope ($SCRIPTS_DIR | path join "dispose.nu") $pok_state [] $LAP_RUN (rec $RUN_PARKED "parked" (good-criteria) []))
if $pok.exit_code != 0 {
    fail $"a parked proposal with its fork note must mark: ($pok.stderr | str substring 0..300)"
}
let pok_marks = ((open --raw $pok_state | from json) | get -o marks | default [] | where {|m| $m.runId == $RUN_PARKED})
if ($pok_marks | length) != 1 or ($pok_marks | get 0 | get verdict) != "parked" {
    fail $"exactly one parked verdict per packet: ($pok_marks | to json -r)"
}

# --- Arm 18 (the door contract): the verdict door's `verdict_settled`
# refusal is the benign settled-skip — ONE mark attempt, no disposition
# note (another writer's verdict is the record), no retry loop, the
# packet drops via the fresh queue read.
let settled_state = (mktemp -t adjudicator-dispose-settled.XXXXXX.json)
write-shim-state $settled_state ((base-state [(run-entry $RUN_SETTLED {state: "open"})] []) | upsert markFail {$RUN_SETTLED: "verdict_settled"})
let settled = (drive-envelope ($SCRIPTS_DIR | path join "dispose.nu") $settled_state [] $LAP_RUN (rec $RUN_SETTLED "enabled" (good-criteria) []))
if $settled.exit_code != 0 {
    fail $"the verdict door's settled answer must be the benign settled-skip, never a stage failure: ($settled.stderr | str substring 0..300)"
}
if ($settled.envelope | get -o preferred_next_label) != "Disposed, next" {
    fail $"the settled-skipped packet still routes onward: ($settled.envelope | get -o preferred_next_label)"
}
let settled_after = (open --raw $settled_state | from json)
if ((($settled_after | get -o marks | default []) | where {|m| $m.runId == $RUN_SETTLED}) | is-not-empty) {
    fail "a settled-refused mark records no verdict — the door refused the write"
}
let settled_notes = ($settled_after | get -o observations | default [] | where {|o|
    $o.runId == $LAP_RUN and ($o.text | str starts-with $"dispose-refused: ($RUN_SETTLED)")
})
if ($settled_notes | is-not-empty) {
    fail $"a settled-skipped proposal records NO disposition note — the door's verdict is the record: ($settled_notes | to json -r)"
}
let mark_attempts = ($settled_after | get -o log | default [] | where {|l|
    (($l.argv | get -o 0 | default '') == 'run') and (($l.argv | get -o 1 | default '') == 'mark')
})
if ($mark_attempts | length) != 1 {
    fail $"NO retry loop — the door's answer ends the mark, exactly one attempt: ($mark_attempts | to json -r)"
}

# --- Arm 19 (the fact-failure discipline): a hard door failure fails
# the stage — the engine retries the sweep (never absorbed, never a
# disposition).
let hard_state = (mktemp -t adjudicator-dispose-hard.XXXXXX.json)
write-shim-state $hard_state ((base-state [(run-entry $RUN_HARD {state: "open"})] []) | upsert markFail {$RUN_HARD: "transport_unavailable"})
let hard = (drive ($SCRIPTS_DIR | path join "dispose.nu") $hard_state [] $LAP_RUN (rec $RUN_HARD "enabled" (good-criteria) []))
if $hard.exit_code == 0 {
    fail $"a hard door failure must fail the stage \(the engine retries\): ($hard.stdout | str substring 0..300)"
}

# --- Arm 20 (the disposition note grammar): the reason note's first
# ULID token is the target run — the settle filter's drop key — and the
# text names the failed rule and the proposed verdict.
let note_after = (open --raw $nocrit_state | from json)
let reason = ($note_after | get -o observations | default [] | where {|o| $o.runId == $LAP_RUN} | get -o 0 | default null)
if $reason == null {
    fail "the disposition note must exist for the grammar arm"
}
if not (($reason | get text) | str starts-with $"dispose-refused: ($RUN_NOCRIT) — criteria-cited") {
    fail $"the note grammar: dispose-refused: <run> — <rule>: <detail>: ($reason | get text)"
}
if not (($reason | get text) | str contains "enabled") {
    fail $"the note names the proposal it refused: ($reason | get text)"
}

end-fail-gate
