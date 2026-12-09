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
# instead). No live server: the shim fakes every door; the argv grammar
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
    ],
    # work#1957: the session arm's closure chain — the clean session PR
    # names its item by the goal convention in the BODY (the title stays
    # convention-free: the parse must read body AND title), the
    # no-convention PR merges with nothing named (the loud skip), and
    # the landed-claim PR names an item no live claim holds (the
    # operator-owned skip).
    claims: [
        {claimId: "claim-session-1", itemKey: "denkhaus/work#901", runId: "01SESSIONCLAIM0000000000000A", lane: "develop", state: "awaiting_merge"}
        {claimId: "claim-landed-1", itemKey: "denkhaus/work#903", runId: "01LANDEDCLAIM0000000000000B", lane: "develop", state: "landed"}
    ],
    nextKey: 9001,
    log: [],
    runs: [
        {runId: "01CLEANRUN0000000000000000A", workflowSlug: "develop", status: "succeeded", title: "clean merge run", pullRequest: {owner: "denkhaus", repo: "fabro", number: 601}, claimedItem: "denkhaus/work#1", project: "fabro"}
        {runId: "01CONFLICTRUN00000000000000B", workflowSlug: "develop", status: "succeeded", title: "the conflicted run", pullRequest: {owner: "denkhaus", repo: "fabro", number: 602}, claimedItem: "denkhaus/work#2", project: "fabro", conflicted: true}
        {runId: "01PRLESSRUN0000000000000000C", workflowSlug: "develop", status: "failed", title: "malformed enabled run", claimedItem: null, project: null}
        {runId: "01PARKEDMERGE00000000000000D", workflowSlug: "develop", status: "succeeded", title: "the parked escalation", pullRequest: {owner: "denkhaus", repo: "fabro", number: 603}, claimedItem: null, project: null}
        {runId: "01SMOKERUN0000000000000000E", workflowSlug: "smoke", status: "succeeded", title: "another workflow's run", claimedItem: null, project: null}
        {runId: "01PENDINGRUN000000000000000F", workflowSlug: "develop", status: "succeeded", title: "the never-adjudicated run", pullRequest: {owner: "denkhaus", repo: "fabro", number: 604}, claimedItem: null, project: null}
        {runId: "01REFUSEDRUN0000000000000010", workflowSlug: "develop", status: "failed", title: "the content-refused run", claimedItem: null, project: null}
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
    # signal, one the door fails outright; work#1957 adds the closure
    # arms — a no-convention merge (the loud skip) and a named item
    # with no live claim (the operator-owned skip).
    pullRequests: [
        {id: "801", title: "the clean session PR", body: "Work denkhaus/work#901: the session arm closes the named item.", state: "open", url: "https://github.com/denkhaus/fabro/pull/801", labels: ["merge:enabled"], headBranch: "fix/801-clean"}
        {id: "802", title: "the conflicting session PR", state: "open", url: "https://github.com/denkhaus/fabro/pull/802", labels: ["merge:enabled"], headBranch: "fix/802-session-branch", conflicted: true}
        {id: "803", title: "the failed session PR", state: "open", url: "https://github.com/denkhaus/fabro/pull/803", labels: ["merge:enabled"], headBranch: "fix/803-failed", failed: true}
        {id: "805", title: "the convention-free session PR", body: "a body with no work-item key anywhere", state: "open", url: "https://github.com/denkhaus/fabro/pull/805", labels: ["merge:enabled"], headBranch: "fix/805-no-convention"}
        {id: "806", title: "Work denkhaus/work#903: no live claim anywhere", state: "open", url: "https://github.com/denkhaus/fabro/pull/806", labels: ["merge:enabled"], headBranch: "fix/806-unclaimed"}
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
# work#1957: two enabled marks land — the run arm's clean merge AND the
# session arm's goal-named claim run.
if ($enabled | length) != 2 {
    fail $"the clean run and the session claim run must be the only enabled marks: ($closable_marks | to json -r)"
}
if ("01CLEANRUN0000000000000000A" not-in ($enabled | get runId)) {
    fail $"the clean run must be marked enabled: ($closable_marks | to json -r)"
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
if ("801" not-in $session_merges) {
    fail $"the clean session PR must merge through the label door: ($session_merges | to json -r)"
}
for refused in ["802" "803"] {
    if ($refused in $session_merges) {
        fail $"session PR #($refused) must never merge through the fast path"
    }
}
let summary = ($sweep.stdout | lines | compact | where {|l| $l | str contains "session arm merged"} | get -o 0 | default "")
if not ($summary | str contains "merged (3) of (5) (0) red") {
    fail $"the lap summary counts the session arm by its own numbers: ($summary)"
}
if not ($summary | str contains "marked (1) goal-named claim run") {
    fail $"the lap summary counts the session arm's goal-named marks: ($summary)"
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

# --- work#1957: the session arm's goal-named closure chain. The clean
# session PR (convention in its BODY) marks its named item's claim run
# closable=enabled — the run arm's mark+close treatment, session half —
# and the verdict rationale observation names the session PR; the
# convention-free merge writes NO mark (the loud skip), and the named
# item with no live claim reports unclaimed instead of guessing.
let session_mark = ($closable_marks | where {|m| $m.runId == "01SESSIONCLAIM0000000000000A"})
if ($session_mark | length) != 1 or ($session_mark.0.verdict != "enabled") {
    fail $"the goal-named claim run must be marked closable=enabled: ($closable_marks | to json -r)"
}
let rationale = ($after | get -o observations | default [] | where {|o| $o.runId == $MERGER_RUN and (($o | get -o text | default '') | str contains 'session PR #801')})
if ($rationale | length) < 1 {
    fail $"the session mark's verdict rationale must name the session PR: ($after | get -o observations | default [] | to json -r)"
}
let closed = ($label_arm | get -o closed | default {marked: [], unclaimed: []})
if ($closed | get -o marked | default []) != [{item: "denkhaus/work#901", run: "01SESSIONCLAIM0000000000000A"}] {
    fail $"the label arm's closed record must name the marked item and its claim run: ($closed | to json -r)"
}
if ($closed | get -o unclaimed | default []) != ["denkhaus/work#903"] {
    fail $"a named item with no live claim must report unclaimed, never guess: ($closed | to json -r)"
}
# The convention-free and unclaimed merges never reach the mark door:
# the only closable marks by this run are the run arm's and the
# goal-named session one (asserted above).
if ($closable_marks | where {|m| $m.verdict == "enabled"} | length) != 2 {
    fail $"no other run may be marked enabled: ($closable_marks | to json -r)"
}
if not ($sweep.stdout | str contains "names no goal-convention item") {
    fail $"the convention-free merge must skip loudly: ($sweep.stdout | str substring 0..400)"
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
# work#1957: the SESSION procedure must carry the goal-named close —
# the resolve pass merges session pull requests too, so its procedure
# names the convention parse and the claim-run mark the fast path
# performs at its own merges.
let session_procedure = (resolve-procedure $resolve_src '### A session packet (a conflicting session pull request)')
if not ($session_procedure | str contains 'work#1957') {
    fail "the resolve prompt's session procedure must carry the goal-named close teaching (work#1957)"
}
if not ($session_procedure | str contains 'closable=enabled') {
    fail "the resolve prompt's session procedure must name the claim-run mark verb (work#1957)"
}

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

rm -f $state
end-fail-gate
print "merger-fast-path-smoke: ok — clean merge + enabled mark, conflict packet, malformed park, parked re-entry, filter, argv grammar, label-arm origin parse, session conflict packet (#802) + summary, goal-named session close marks the claim run with the rationale on record and the no-convention/unclaimed merges skip loudly (#1957), resolve union rule in both procedures (#1880)"

# Sourcing fast-path.nu imports its `def main`; nu auto-invokes it after
# the top level runs — exit explicitly so the smoke never reaches it.
exit 0
