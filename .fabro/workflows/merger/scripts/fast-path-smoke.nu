#!/usr/bin/env nu
# Smoke test for the merger fast path (ADR-0039 stage E,
# denkhaus/work#1107): drives fast-path.nu end to end through the
# channel shim — the clean mass merges through the door and marks
# closable=enabled, a conflicted merge routes to the agent pass as a
# packet (the merge_conflict signal), a malformed PR-less enabled run
# parks, parked runs re-enter as packets, and the label arm routes a
# CONFLICTING session pull request to the agent pass as a packet of its
# own (denkhaus/work#1869: no run behind it — the pull request and its
# head branch are the identity), naming it in the lap summary, and pins
# the resolve prompt's union rule (denkhaus/work#1880): BOTH procedures
# in prompts/resolve.md carry the append-only-union teaching the packet
# is worked with. The smoke machine is
# SKIPPED in this drive (cargo check has no place in a unit smoke: the
# --smoke flag short-circuits before the tree work, and the smoke
# helper's transport arms are pinned by the fixture's conflicted run
# instead) — EXCEPT the path-adaptive shape arm (denkhaus/work#1944):
# its red-first and green drives run the REAL smoke-merged-tree
# against a fixture git repo (real fetch/checkout/diff/restore, a
# PATH-shimmed fake cargo standing in for the toolchain). No live
# server: the shim fakes every door; the argv grammar
# against the REAL parser is pinned below (the closeout-smoke
# precedent).

const SCRIPTS_DIR = (path self | path dirname)

use ../../../scripts/lib/smoke_harness.nu [
    start-fail-log, fail, end-fail-gate, write-shim-state, drive, refuses-missing-server, pin-argvs
]
load-env {SMOKE_FAIL_LOG: (start-fail-log 'merger-fast-path-smoke')}

# The fixture worklist: three merge-enabled develop runs (clean,
# conflicted, PR-less malformed), one parked re-entry, one smoke
# workflow's run (the filter keeps it out), and the work#1126 arms —
# one merge-pending run (never adjudicated) and one merge-refused run
# (content rejected): the REQUIREMENT must keep both out of the merger
# worklist entirely.
const MERGER_RUN = "01MERGER00000000000000000A"
let state = (mktemp -t merger-fast-path.XXXXXX.json)
write-shim-state $state {
    items: [
        {itemKey: "denkhaus/work#1", title: "The clean landing", body: "the item body", state: "open", labels: []}
        {itemKey: "denkhaus/work#2", title: "The conflicted landing", body: "the item body", state: "open", labels: []}
        {itemKey: "denkhaus/work#5", title: "The archived-superseded item", body: "the item body", state: "closed", labels: []}
        {itemKey: "denkhaus/work#9", title: "The session-landed stale-open item", body: "the item body", state: "open", labels: []}
    ],
    claims: [
        # work#1957: the goal-named item's live claim — the lap that
        # picked it and parked (the stale-open class specimen).
        {claimId: "c9", itemKey: "denkhaus/work#9", runId: "01SESSIONLAP000000000000009", lane: "develop", state: "granted", projectId: "fabro"}
    ],
    nextKey: 9001,
    log: [],
    runs: [
        {runId: "01CLEANRUN0000000000000000A", workflowSlug: "develop", status: "succeeded", title: "clean merge run", pullRequest: {owner: "denkhaus", repo: "fabro", number: 601}, claimedItem: "denkhaus/work#1", project: "fabro"}
        {runId: "01CONFLICTRUN00000000000000B", workflowSlug: "develop", status: "succeeded", title: "the conflicted run", pullRequest: {owner: "denkhaus", repo: "fabro", number: 602}, claimedItem: "denkhaus/work#2", project: "fabro", conflicted: true}
        {runId: "01PRLESSRUN0000000000000000C", workflowSlug: "develop", status: "failed", title: "malformed enabled run", claimedItem: null, project: null}
        {runId: "01PARKEDMERGE00000000000000D", workflowSlug: "develop", status: "succeeded", title: "the parked escalation", pullRequest: {owner: "denkhaus", repo: "fabro", number: 603}, claimedItem: "denkhaus/work#5", project: "fabro"}
        {runId: "01SMOKERUN0000000000000000E", workflowSlug: "smoke", status: "succeeded", title: "another workflow's run", claimedItem: null, project: null}
        {runId: "01PENDINGRUN000000000000000F", workflowSlug: "develop", status: "succeeded", title: "the never-adjudicated run", pullRequest: {owner: "denkhaus", repo: "fabro", number: 604}, claimedItem: null, project: null}
        {runId: "01REFUSEDRUN0000000000000010", workflowSlug: "develop", status: "failed", title: "the content-refused run", claimedItem: null, project: null}
        # work#1957: the parked lap that claimed the session-landed item
        # — its claim is live (the run end is claim-blind), no merge
        # mark (the merger worklist never picks it up).
        {runId: "01SESSIONLAP000000000000009", workflowSlug: "develop", status: "succeeded", title: "the stale-open item's parked lap", claimedItem: "denkhaus/work#9", project: "fabro"}
    ],
    marks: [
        # The adjudicator enabled every worklist run's merge (the
        # closable queue's premise); one carries a parked CLOSABLE from
        # an earlier pass. The pending run carries NO merge mark; the
        # refused run's merge verdict is refused — the work#1126 arms.
        {runId: "01CLEANRUN0000000000000000A", field: "merge", verdict: "enabled", byRun: "01PREVPASS0000000000000000"}
        {runId: "01CONFLICTRUN00000000000000B", field: "merge", verdict: "enabled", byRun: "01PREVPASS0000000000000000"}
        {runId: "01PRLESSRUN0000000000000000C", field: "merge", verdict: "enabled", byRun: "01PREVPASS0000000000000000"}
        {runId: "01PARKEDMERGE00000000000000D", field: "merge", verdict: "enabled", byRun: "01PREVPASS0000000000000000"}
        {runId: "01REFUSEDRUN0000000000000010", field: "merge", verdict: "refused", byRun: "01PREVPASS0000000000000000"}
        {runId: "01PARKEDMERGE00000000000000D", field: "closable", verdict: "parked", byRun: "01PREVMERGER00000000000000F"}
    ],
    observations: [],
    radius: {},
    merges: [],
    # The label arm's worklist (denkhaus/work#1869): one clean session
    # pull request, one the door declines with the typed conflict
    # signal, one the door fails outright — and (work#1957) one clean
    # merge whose body names a goal-convention work item and one clean
    # merge without the convention (the loud-skip arm).
    pullRequests: [
        {id: "801", title: "the clean session PR", state: "open", url: "https://github.com/denkhaus/fabro/pull/801", labels: ["merge:enabled"], headBranch: "fix/801-clean", body: "Work denkhaus/work#9: the session landing that names its item"}
        {id: "802", title: "the conflicting session PR", state: "open", url: "https://github.com/denkhaus/fabro/pull/802", labels: ["merge:enabled"], headBranch: "fix/802-session-branch", conflicted: true}
        {id: "803", title: "the failed session PR", state: "open", url: "https://github.com/denkhaus/fabro/pull/803", labels: ["merge:enabled"], headBranch: "fix/803-failed", failed: true}
        {id: "804", title: "the convention-less session PR", state: "open", url: "https://github.com/denkhaus/fabro/pull/804", labels: ["merge:enabled"], headBranch: "fix/804-no-convention", body: "a body that names no item the close chain may guess"}
    ],
    sessionMerges: [],
}

# --- The sweep drive (engine-mode argv; the routing envelope must land)
let sweep = (drive ($SCRIPTS_DIR | path join "fast-path.nu") $state [--smoke] $MERGER_RUN)
if $sweep.exit_code != 0 {
    fail $"the sweep must exit 0: ($sweep.stderr | str substring 0..300)"
}

# The clean run merged through the door and marked closable=enabled.
let after = (open --raw $state | from json)
let merges = ($after | get -o merges | default [])
if ("01CLEANRUN0000000000000000A" in ($merges | get -o runId | default [])) == false {
    fail $"the clean run must merge through the door: ($merges | to json -r)"
}
let closable_marks = ($after.marks | where {|m| $m.field == "closable" and $m.byRun == $MERGER_RUN})
let enabled = ($closable_marks | where {|m| $m.verdict == "enabled"})
if ($enabled | length) != 2 {
    fail $"the clean run and the session close's claim run must be the enabled marks: ($closable_marks | to json -r)"
}
if ("01CLEANRUN0000000000000000A" not-in ($enabled | get runId)) {
    fail $"the clean run must be marked closable=enabled: ($closable_marks | to json -r)"
}
if ("01SESSIONLAP000000000000009" not-in ($enabled | get runId)) {
    fail $"the session close chain must mark the goal-named item's claim run closable=enabled \(work#1957\): ($closable_marks | to json -r)"
}

# The conflicted run: NO merge, NO mark — a packet for the agent pass.
if ("01CONFLICTRUN00000000000000B" in ($merges | get -o runId | default [])) {
    fail "the conflicted run must not merge through the fast path"
}
if (($closable_marks | where {|m| $m.runId == "01CONFLICTRUN00000000000000B"}) | length) != 0 {
    fail "the conflicted run must carry no fast-path verdict"
}
let integration = (try { $sweep.stdout | lines | compact | where {|l| $l | str starts-with '{'} | last | from json } catch { null })
if $integration == null {
    fail $"the smoke drive must print its integration record: ($sweep.stdout | str substring 0..300)"
}
let packets = ($integration | get -o packets | default [])
let packet_ids = ($packets | get -o run_id | default [])
if ("01CONFLICTRUN00000000000000B" not-in $packet_ids) {
    fail $"the conflicted run must packet for the agent pass: ($packets | to json -r)"
}
if ("01PARKEDMERGE00000000000000D" not-in $packet_ids) {
    fail $"the parked run must re-enter as a packet: ($packets | to json -r)"
}

# work#1910: the parked packet carries the claimed item INLINE — the
# full provider-stable key, its project, and the acceptance fold (the
# operator-archived item reads closed_unlanded: closed while the claim
# still holds). That inline state is what lets the resolve pass settle
# archived-superseded refused without any door read.
let parked_packet = ($packets | where {|p| ($p | get -o run_id | default '') == "01PARKEDMERGE00000000000000D"} | get -o 0 | default null)
if $parked_packet == null {
    fail "the parked run must be a packet"
}
if (($parked_packet | get -o work_item | default null) != "denkhaus/work#5") {
    fail $"the parked packet must carry the claimed item's full key: ($parked_packet | to json -r)"
}
if (($parked_packet | get -o project | default null) != "fabro") {
    fail $"the parked packet must carry the claim's project: ($parked_packet | to json -r)"
}
if (($parked_packet | get -o acceptance | default null) != "closed_unlanded") {
    fail $"the parked packet must carry the closed item's acceptance fold: ($parked_packet | to json -r)"
}

# The conflicted run's packet carries its claimed item inline too (the
# same work#1910 decoration, the waiting fold of an open item).
let conflict_packet = ($packets | where {|p| ($p | get -o run_id | default '') == "01CONFLICTRUN00000000000000B"} | get -o 0 | default null)
if $conflict_packet == null {
    fail "the conflicted run must be a packet"
}
if (($conflict_packet | get -o work_item | default null) != "denkhaus/work#2") {
    fail $"the conflict packet must carry the claimed item's full key: ($conflict_packet | to json -r)"
}

# The malformed PR-less run parks (the operator escalation), never
# merges.
let malformed = ($closable_marks | where {|m| $m.runId == "01PRLESSRUN0000000000000000C" and $m.verdict == "parked"})
if ($malformed | length) != 1 {
    fail $"the PR-less enabled run must park: ($closable_marks | to json -r)"
}
if ("01PRLESSRUN0000000000000000C" in ($merges | get -o runId | default [])) {
    fail "the PR-less run must never reach the merge door"
}
# The workflow filter kept the smoke run out.
if ("01SMOKERUN0000000000000000E" in ($merges | get -o runId | default [])) {
    fail "the smoke workflow's run leaked through the filter"
}

# The work#1126 arms: the merge-pending and merge-refused runs never
# reach the merge door, never carry a verdict, never packet — the
# requirement keeps them out of the worklist entirely.
for excluded in ["01PENDINGRUN000000000000000F" "01REFUSEDRUN0000000000000010"] {
    if ($excluded in ($merges | get -o runId | default [])) {
        fail $"($excluded) must never reach the merge door — the requirement excludes it"
    }
    if (($closable_marks | where {|m| $m.runId == $excluded}) | length) != 0 {
        fail $"($excluded) must carry no fast-path verdict — the requirement excludes it"
    }
    if ($excluded in $packet_ids) {
        fail $"($excluded) must not packet for the agent pass — the requirement excludes it"
    }
}

# --- The label arm (denkhaus/work#1869): the conflicting session pull
# request comes out as a PACKET keyed on the pull request (no run id,
# the head branch named), the clean one merges and leaves the open
# worklist, the failed one is a reported failure — and the summary
# line names the conflicting PR by its own number, never folded into
# the red count.
let session_packets = ($packets | where {|pk| ($pk | get -o run_id) == null })
if ($session_packets | length) != 1 {
    fail $"exactly one session packet must reach the agent pass: ($session_packets | to json -r)"
}
let session_packet = ($session_packets | get 0)
if $session_packet.kind != "conflict" or $session_packet.pull_request != "802" {
    fail $"the conflicting session PR must be the packet, keyed on its id: ($session_packet | to json -r)"
}
if $session_packet.branch != "fix/802-session-branch" {
    fail $"the session packet names the head branch the resolve pass materializes: ($session_packet | to json -r)"
}
let session_merges = ($after | get -o sessionMerges | default [] | get -o id | default [])
if ("801" not-in $session_merges) or ("804" not-in $session_merges) {
    fail $"both clean session PRs must merge through the label door: ($session_merges | to json -r)"
}
for refused in ["802" "803"] {
    if ($refused in $session_merges) {
        fail $"session PR #($refused) must never merge through the fast path"
    }
}
let summary = ($sweep.stdout | lines | compact | where {|l| $l | str contains "session arm merged"} | get -o 0 | default "")
if not ($summary | str contains "merged (2) of (4) (0) red") {
    fail $"the lap summary counts the session arm by its own numbers: ($summary)"
}
if not ($summary | str contains "conflicting session PRs packeted for the resolve pass: #802") {
    fail $"the lap summary names the conflicting session PR by its number: ($summary)"
}
if not ($summary | str contains "FAILED the door: #803") {
    fail $"the lap summary names the failed session PR by its number: ($summary)"
}
let label_arm = ($integration | get -o label_arm | default {})
if (($label_arm | get -o conflicts | default []) | length) != 1 or (($label_arm | get -o failed | default []) | length) != 1 {
    fail $"the integration record carries the label arm's conflicts and failures: ($label_arm | to json -r)"
}

# --- The session close chain (denkhaus/work#1957): the goal-named item
# of a green session landing CLOSES at the merge — its live claim run
# is marked closable=enabled (the mark half, pinned above), the close
# door lands the claim merge-complete (the item is closed), and a
# convention-less merge leaves its item OPEN with a loud skip line.
let item9 = ($after.items | where {|it| $it.itemKey == "denkhaus/work#9"} | get -o 0 | default null)
if ($item9 | get -o state | default '') != 'closed' {
    fail $"the goal-named item must close at the session merge \(work#1957\): ($item9 | to json -r)"
}
let item1 = ($after.items | where {|it| $it.itemKey == "denkhaus/work#1"} | get -o 0 | default null)
if ($item1 | get -o state | default '') != 'open' {
    fail $"the run arm's item stays the closing pass's own: ($item1 | to json -r)"
}
let session_closed = ($label_arm | get -o closed | default [])
if ($session_closed | length) != 1 or (($session_closed | get -o 0 | default {}) | get -o item | default '') != 'denkhaus/work#9' {
    fail $"the label arm's record names the closed goal-named item: ($session_closed | to json -r)"
}
if not ($summary | str contains "closed (1) goal-named item") {
    fail $"the lap summary counts the session close chain's landed close: ($summary)"
}
let skip_line = ($sweep.stdout | lines | compact | where {|l| $l | str contains "#804 names no goal-convention item"} | get -o 0 | default "")
if ($skip_line | is-empty) {
    fail $"a convention-less session merge must skip loudly \(work#1957\): ($sweep.stdout | str substring 0..300)"
}
# The close argv landed through the door with the session reason.
let close_log = ($after.log | where {|e| $e.argv | any {|a| $a == 'close'} } | get -o 0 | default null)
if $close_log == null {
    fail "the session close chain must drive the work close door"
}
if (($close_log.flags | get -o reason | default '') | str contains '#801') == false {
    fail $"the close reason names the session pull request: ($close_log | to json -r)"
}

# --- The resolve prompt's union rule (denkhaus/work#1880): the session
# conflict packet is worked by the resolve pass, so BOTH procedures in
# prompts/resolve.md — the session one AND the run one — must carry the
# append-only-union teaching: an append-only store such as a
# `.mulch/**/*.jsonl` expertise file is a UNION and the resolution
# re-applies both sides' appends (a rebase) instead of hand-merging. A
# session procedure without it turns every `.mulch` append conflict
# into a manual merge the run arm never performs.
def resolve-procedure [src: string, header: string]: nothing -> string {
    let after = ($src | split row $header | get 1)
    $after | split row '### ' | get 0
}
let resolve_src = (open --raw ($SCRIPTS_DIR | path join '..' 'prompts' 'resolve.md'))
for arm in ['### A session packet (a conflicting session pull request)' '### A run packet'] {
    let body = (resolve-procedure $resolve_src $arm)
    if not ($body | str contains 'expertise file is a UNION') {
        fail $"the resolve prompt's ($arm) procedure must carry the append-only-union teaching (denkhaus/work#1880)"
    }
    if not ($body | str contains '.mulch/**/*.jsonl') {
        fail $"the resolve prompt's ($arm) procedure must name the append-only store the union rule covers: (.mulch/**/*.jsonl)"
    }
    if not ($body | str contains 'rebase') {
        fail $"the resolve prompt's ($arm) procedure must state the rebase attempt the union rule rides on (denkhaus/work#1880)"
    }
}

# --- The empty label arm (denkhaus/work#2142): the LIVE production
# shape — the label door answers {"data": []} on every lap with no
# admitted session pull request, so label-arm takes its is-empty early
# return. That return predates the close chain (the #933 record-shape
# drift): its record used to lack the close keys, and the summary's
# non-optional `$label.closed` crashed the sweep (column_not_found) —
# a green-looking gear failing every lap while the worklist waited.
# The pin: a non-empty worklist behind the empty label arm completes
# end to end — the run merges, the mark lands, the summary counts
# closed (0), and the integration record's label arm carries the close
# keys on every return shape.
let empty_arm_state = (mktemp -t merger-fast-path.XXXXXX.json)
write-shim-state $empty_arm_state {
    items: [],
    claims: [],
    nextKey: 9002,
    log: [],
    runs: [
        {runId: "01EMPTYARM0000000000000000A", workflowSlug: "develop", status: "succeeded", title: "the queued run behind an empty label arm", pullRequest: {owner: "denkhaus", repo: "fabro", number: 936}, claimedItem: "denkhaus/work#2054", project: "fabro"}
    ],
    marks: [
        {runId: "01EMPTYARM0000000000000000A", field: "merge", verdict: "enabled", byRun: "01PREVPASS0000000000000000"}
    ],
    observations: [],
    radius: {},
    merges: [],
    pullRequests: [],
    sessionMerges: [],
}
let empty_arm = (drive ($SCRIPTS_DIR | path join "fast-path.nu") $empty_arm_state [--smoke] $MERGER_RUN)
if $empty_arm.exit_code != 0 {
    fail $"the empty label arm must not crash the sweep \(work#2142\): ($empty_arm.stderr | str substring 0..300)"
}
let empty_after = (open --raw $empty_arm_state | from json)
if ("01EMPTYARM0000000000000000A" not-in ($empty_after | get -o merges | default [] | get -o runId | default [])) {
    fail $"the queued run must merge behind an empty label arm: ($empty_after | get -o merges | default [] | to json -r)"
}
let empty_marks = ($empty_after.marks | where {|m| $m.field == "closable" and $m.runId == "01EMPTYARM0000000000000000A" and $m.verdict == "enabled" and $m.byRun == $MERGER_RUN})
if ($empty_marks | length) != 1 {
    fail $"the queued run must be marked closable=enabled behind an empty label arm: ($empty_after.marks | to json -r)"
}
let empty_summary = ($empty_arm.stdout | lines | compact | where {|l| $l | str contains "session arm merged"} | get -o 0 | default "")
if not ($empty_summary | str contains "session arm merged (0) of (0)") or not ($empty_summary | str contains "closed (0) goal-named item") {
    fail $"the empty label arm's summary counts the close chain by zero \(work#2142\): ($empty_summary)"
}
let empty_integration = (try { $empty_arm.stdout | lines | compact | where {|l| $l | str starts-with '{'} | last | from json } catch { null })
let empty_label_arm = ($empty_integration | get -o label_arm | default {})
for close_key in ["closed" "close_deferred" "close_skipped"] {
    if (($empty_label_arm | get -o $close_key | default null) == null) {
        fail $"the label arm's record must carry ($close_key) on EVERY return shape \(work#2142\): ($empty_label_arm | to json -r)"
    }
}
rm -f $empty_arm_state

# --- The path-adaptive shape arm (denkhaus/work#1944, the #804
# window): the red-first drive. A fixture line — a bare origin plus a
# work checkout whose remote-tracking ref is rewound to the pre-merge
# base (the engine sandbox's shape: the SERVER merges, the sandbox
# never pushed) — integrates a loop-asset change (a workflow.fabro
# edit, NO snapshot update). A fake cargo on PATH answers the
# workspace check green and the fabro-dot suite red (the stale-snap
# stand-in): the smoke must go red, NAME the shape pin, and park the
# run (closable:parked). The green arm integrates a non-loop-asset
# change: the shape suite is never invoked and the run enables.
# git plumbing is REAL (fetch, merged-tip checkout, diff base,
# restore); only cargo is faked — the real suite's sensitivity is
# proven by the shape pin itself (the checked_in_workflows insta
# snapshot in fabro-dot).
let shape_run = "01SHAPERUN000000000000000A"
let fake_bin = (mktemp -d -t merger-fake-cargo.XXXXXX)
let fake_cargo = ($fake_bin | path join 'cargo')
# The fake cargo (sh, so the merger's cargo argvs arrive verbatim as
# "$*"): logs every invocation, answers the workspace check green and
# the fabro-dot shape suite red — the stale-snap stand-in.
([
    '#!/bin/sh'
    'echo "$*" >> "$FAKE_CARGO_LOG"'
    'if [ "$*" = "nextest run -p fabro-dot" ]; then'
    '  echo "fake nextest red: the checked-in shape snapshot is stale (the #804 stand-in)" >&2'
    '  exit 1'
    'fi'
] | str join (char nl)) | save -f $fake_cargo
chmod +x $fake_cargo

# One fixture: a bare line origin + a stale work checkout with the
# change (change_path/change_text) merged into the line. Returns the
# work repo path; the caller drives fast-path.nu from inside it.
def build-shape-fixture [name: string, change_path: string, change_text: string]: nothing -> string {
    let fx = (mktemp -d -t $"merger-shape-($name).XXXXXX")
    let bare = ($fx | path join 'origin.git')
    let work = ($fx | path join 'work')
    git init --bare -q -b denkhaus $bare
    git init -q -b main $work
    git -C $work config user.email smoke@localhost
    git -C $work config user.name merger-smoke
    git -C $work remote add origin $bare
    "base" | save -f ($work | path join 'README.md')
    git -C $work add README.md
    git -C $work commit -qm "base"
    let base_sha = (git -C $work rev-parse HEAD)
    git -C $work checkout -q -b change
    mkdir ($work | path join ($change_path | path dirname))
    $change_text | save -f ($work | path join $change_path)
    git -C $work add -- $change_path
    git -C $work commit -qm "the merged change"
    git -C $work push -q origin change:denkhaus
    git -C $work checkout -q main
    # The stale remote-tracking ref: the engine sandbox never pushed
    # the merge itself — rewind origin/denkhaus to the pre-merge base
    # so the smoke's diff base is the PRE-merge line.
    git -C $work update-ref refs/remotes/origin/denkhaus $base_sha
    $work
}

def shape-drive-state [path: string]: nothing -> nothing {
    write-shim-state $path {
        items: [],
        claims: [],
        nextKey: 9101,
        log: [],
        runs: [
            {runId: "01SHAPERUN000000000000000A", workflowSlug: "develop", status: "succeeded", title: "the loop-asset landing", pullRequest: {owner: "denkhaus", repo: "fabro", number: 901}, claimedItem: null, project: null}
        ],
        marks: [
            {runId: "01SHAPERUN000000000000000A", field: "merge", verdict: "enabled", byRun: "01PREVPASS0000000000000000"}
        ],
        observations: [],
        radius: {},
        merges: [],
        pullRequests: [],
        sessionMerges: [],
    }
}

# Drive fast-path.nu for real (no --smoke) from inside the fixture
# work repo, with the fake cargo first on PATH and its invocation log
# named by FAKE_CARGO_LOG. Returns the complete-wrapped drive record.
# (PATH is set by direct scoped mutation — nu's with-env does not
# apply a PATH record to externals.)
def drive-shape [work: string, state: string, fake_bin: string]: nothing -> any {
    let here = $env.PWD
    let path_before = $env.PATH
    let cargo_log = ($work | path join 'cargo-invocations.log')
    touch $cargo_log
    cd $work
    $env.PATH = ($env.PATH | prepend $fake_bin)
    $env.FAKE_CARGO_LOG = $cargo_log
    let record = (drive ($SCRIPTS_DIR | path join "fast-path.nu") $state [] $MERGER_RUN)
    $env.PATH = $path_before
    cd $here
    $record
}

# The RED arm: a workflow.fabro shape change without its snapshot —
# the smoke parks the run and names the shape pin.
let red_work = (build-shape-fixture 'red' '.fabro/workflows/merger/workflow.fabro' 'digraph merger { start -> exit }')
let red_state = (mktemp -t merger-fast-path.XXXXXX.json)
shape-drive-state $red_state
let red = (drive-shape $red_work $red_state $fake_bin)
if $red.exit_code != 0 {
    fail $"the red-smoke sweep must complete \(a red smoke parks, it does not fail the stage\): ($red.stderr | str substring 0..300)"
}
let red_after = (open --raw $red_state | from json)
if ($shape_run not-in ($red_after | get -o merges | default [] | get -o runId | default [])) {
    fail $"the red-arm run must merge through the door before the smoke: ($red_after | get -o merges | default [] | to json -r)"
}
let red_marks = ($red_after.marks | where {|m| $m.field == "closable" and $m.runId == $shape_run and $m.verdict == "parked" and $m.byRun == $MERGER_RUN})
if ($red_marks | length) != 1 {
    fail $"a red shape smoke must park the run as closable:parked \(work#1944\): ($red_after.marks | to json -r)"
}
if not ($red.stderr | str contains 'fabro-dot shape pin') {
    fail $"the red shape smoke must NAME the shape pin in its output \(work#1944\): ($red.stderr | str substring 0..300)"
}
let red_log = (open --raw ($red_work | path join 'cargo-invocations.log'))
if not ($red_log | str contains 'nextest run -p fabro-dot') {
    fail $"a merged loop-asset diff must select the fabro-dot shape suite \(work#1944\): ($red_log | str substring 0..300)"
}
let red_integration = (try { $red.stdout | lines | compact | where {|l| $l | str starts-with '{'} | last | from json } catch { null })
if ($shape_run not-in ($red_integration.context_updates."output.integration".smoke_parked | default [])) {
    fail $"the integration record's smoke_parked must carry the red-smoke run \(work#1944\): ($red_integration | to json -r)"
}
rm -rf $red_state ($red_work | path dirname)

# The GREEN arm: a non-loop-asset merged change — the shape suite is
# never invoked and the run enables.
let green_work = (build-shape-fixture 'green' 'docs/note.md' 'a non-loop-asset change')
let green_state = (mktemp -t merger-fast-path.XXXXXX.json)
shape-drive-state $green_state
let green = (drive-shape $green_work $green_state $fake_bin)
if $green.exit_code != 0 {
    fail $"the green adaptive sweep must complete: ($green.stderr | str substring 0..300)"
}
let green_after = (open --raw $green_state | from json)
let green_marks = ($green_after.marks | where {|m| $m.field == "closable" and $m.runId == $shape_run and $m.verdict == "enabled" and $m.byRun == $MERGER_RUN})
if ($green_marks | length) != 1 {
    fail $"a non-loop-asset merged diff must keep the smoke green and enable the run \(work#1944\): ($green_after.marks | to json -r)"
}
let green_log = (open --raw ($green_work | path join 'cargo-invocations.log'))
if ($green_log | str contains 'nextest run -p fabro-dot') {
    fail $"a non-loop-asset merged diff must NOT select the fabro-dot shape suite \(work#1944\): ($green_log | str substring 0..300)"
}
rm -rf $green_state ($green_work | path dirname)
rm -rf $fake_bin

# --- Negative arm: a missing FABRO_SERVER is refused loudly.
refuses-missing-server ($SCRIPTS_DIR | path join "fast-path.nu") $state

# --- The real-parser argv pin (the closeout-smoke precedent): the
# merge facade's grammar is verb-first, and the queue's requirement
# filter must parse against the REAL binary on a dead server.
do {
    let dead = "http://127.0.0.1:1"
    pin-argvs $dead [
        [run queue --field closable --requires merge=enabled --workflow develop --json --server $dead]
        [run merge "01M5844J1FDD" --server $dead]
        # work#1957: the session close chain's two new outbound argvs —
        # the claims join and the close door — parse against the real
        # parser too.
        [work --server $dead claims --project self --json]
        [work --server $dead close --project fabro "denkhaus/work#9" --reason "landed via session merge #801 (work#1957)"]
    ]
}

# --- The label arm's origin parse (work#1205): provider-agnostic — the
# forge host is irrelevant, the repository spelling is the contract.
use fast-path.nu origin-repo
def expect-repo [url: string, want: any]: nothing -> nothing {
    let got = (origin-repo $url)
    if $got != $want {
        print -e $"smoke: FAIL — origin-repo '($url)' gave '($got)', wanted '($want)'"
        exit 1
    }
}
expect-repo "https://github.com/denkhaus/fabro.git" "denkhaus/fabro"
expect-repo "https://forgejo.example/acme/widgets.git" "acme/widgets"
expect-repo "git@github.com:denkhaus/fabro.git" "denkhaus/fabro"
expect-repo "https://github.com/denkhaus/fabro" "denkhaus/fabro"
expect-repo "not-a-remote" null

# --- The goal-convention parse (work#1957): convention-scoped — only
# the `Work <owner/repo#n>:` shape closes, never a guessed link (a
# bare #n, a bare work#n, a mention without the Work head).
use fast-path.nu goal-named-items
def expect-items [title: string, body: string, want: list<string>]: nothing -> nothing {
    let got = (goal-named-items $title $body)
    if $got != $want {
        print -e $"smoke: FAIL — goal-named-items gave ($got | to json -r), wanted ($want | to json -r)"
        exit 1
    }
}
expect-items "Work denkhaus/work#1476: fix the thing" "" ["denkhaus/work#1476"]
expect-items "" "Work work#1453: the session goal" ["denkhaus/work#1453"]
expect-items "Work denkhaus/work#1: a" "Work denkhaus/work#2: b" ["denkhaus/work#1" "denkhaus/work#2"]
expect-items "mentions #1453 and bare work#9" "" []
expect-items "no convention here" "see denkhaus/work#9 (a bare link, no Work head)" []
expect-items "worked on denkhaus/work#9 yesterday" "" []

# --- The path-adaptive selection arms (denkhaus/work#1944): the pure
# classifier the smoke's shape arm keys on — the SAME predicate
# verify.nu's loop-asset arm uses, pinned on every selection edge:
# workflow assets and run skills select, crate and root-script paths
# do not (`.fabro/scripts/**` keeps its own battery discipline).
use fast-path.nu loop-asset-diff?
def expect-select [paths: list<string>, want: bool]: nothing -> nothing {
    let got = (loop-asset-diff? $paths)
    if $got != $want {
        fail $"loop-asset-diff? gave ($got), wanted ($want): ($paths | to json -r)"
    }
}
expect-select [".fabro/workflows/merger/workflow.fabro"] true
expect-select [".fabro/skills/rust-style-guide/SKILL.md"] true
expect-select [".fabro/workflows/merger/workflow.fabro" "lib/components/fabro-dot/src/lib.rs"] true
expect-select ["lib/components/fabro-dot/src/lib.rs"] false
expect-select ["scripts/verify.nu"] false
expect-select [".fabro/scripts/lib/verification_commons.nu"] false
expect-select ["README.md" "docs/note.md"] false
expect-select [] false

rm -f $state
end-fail-gate
print "merger-fast-path-smoke: ok — clean merge + enabled mark, conflict packet, malformed park, parked re-entry, filter, argv grammar, label-arm origin parse, session conflict packet (#802) + summary, resolve union rule in both procedures (#1880), session close chain closes the goal-named item at the merge (#1957), empty label arm completes the sweep with the close keys on every return shape (#2142), the path-adaptive shape arm parks a merged loop-asset diff without its snap update naming the shape pin and never selects the suite on a non-loop-asset diff (work#1944)"

# Sourcing fast-path.nu imports its `def main`; nu auto-invokes it after
# the top level runs — exit explicitly so the smoke never reaches it.
exit 0
