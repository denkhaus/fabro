#!/usr/bin/env nu
# Smoke test for the adjudicator fast path (ADR-0039 stage D part 2,
# denkhaus/work#1107): drives fast-path.nu end to end through the
# channel shim — the trivial mass marks directly (split by pull
# request), non-trivial runs route to the agent pass as packets
# (painpoints, radius, parked re-entry), duplicate fact heads collapse
# (the engine-retry dedupe), and the routing envelope matches the
# engine's command-stage contract. No live server: the shim fakes every
# door; the argv grammar against the REAL parser is pinned separately
# below (the closeout-smoke precedent).

const SCRIPTS_DIR = (path self | path dirname)

use ../../../scripts/lib/smoke_harness.nu [
    start-fail-log, fail, end-fail-gate, write-shim-state, drive, drive-envelope, refuses-missing-server, pin-argvs, shim-env, SHIM
]
load-env {SMOKE_FAIL_LOG: (start-fail-log 'adjudicator-fast-path-smoke')}

# The fixture worklist: four develop runs plus a smoke run (the filter
# keeps it out), one live run (never queues).
const ADJUDICATOR_RUN = "01ADJUDICATOR00000000000000A"

# work#1419 fold: the already-landed evidence notes as ONE constant per
# run — the state fixture and the verbatim pin share the same string, so
# the pin asserts the park carries the note byte-for-byte (no retyped
# near-copy that could drift).
const LANDED_NOTE_A = "already landed: denkhaus/work#4 — fix in 6d7cf0f0b; per criterion: schema pins PASS (worktree grep), vendor pins PASS (worktree); residual: none"
const LANDED_NOTE_B = "ALREADY LANDED: denkhaus/work#5 — fix in 15e3525f9; per criterion: c1 PASS (worktree); residual: the follow-up stays open"
let state = (mktemp -t adjudicator-fast-path.XXXXXX.json)
const SWEEP_FIXTURE = {
    items: [
        {itemKey: "denkhaus/work#1", title: "Make the frobnicator queue bounded", body: "the item body", state: "open", labels: []}
        {itemKey: "denkhaus/work#2", title: "Clean the residual cache key", body: "the item body", state: "open", labels: [], updatedAt: "2026-11-20T11:00:00Z"}
        {itemKey: "denkhaus/work#3", title: "The radius blocker", body: "the item body", state: "open", labels: []}
        # work#1523: the gate's fixture halves — item #6 has not moved
        # since its run completed (stale: no packet), item #7 moved
        # after (fresh: the operator's answer, re-enters).
        {itemKey: "denkhaus/work#6", title: "The stale fork", body: "the item body", state: "open", labels: [], updatedAt: "2026-11-20T09:00:00Z"}
        {itemKey: "denkhaus/work#7", title: "The freshly answered fork", body: "the item body", state: "open", labels: [], updatedAt: "2026-11-20T10:30:00Z"}
    ],
    claims: [],
    nextKey: 9001,
    log: [],
    runs: [
        {runId: "01TRIVIALPR00000000000000000", workflowSlug: "develop", status: "succeeded", title: "clean trivial run", pullRequest: {owner: "denkhaus", repo: "fabro", number: 501}, claimedItem: "denkhaus/work#1", project: "fabro"}
        {runId: "01TRIVIALNOPR0000000000000000", workflowSlug: "develop", status: "failed", title: "failed without a pull request", claimedItem: null, project: null}
        {runId: "01PAINPoinTRUN000000000000000", workflowSlug: "develop", status: "succeeded", title: "run with painpoints", pullRequest: {owner: "denkhaus", repo: "fabro", number: 502}, claimedItem: "denkhaus/work#2", project: "fabro-test"}
        {runId: "01PARKEDRUN00000000000000000", workflowSlug: "develop", status: "succeeded", title: "the parked escalation", pullRequest: null, claimedItem: "denkhaus/work#2", project: "fabro", completedAt: "2026-11-20T10:00:00Z"}
        # work#1523: the comment gate — two parked re-entries with
        # claimed items. The STALE one's item has not moved since the
        # run completed (updatedAt before completed_at): no packet, the
        # run waits. The FRESH one's item moved after completion (the
        # operator's answer landed): it re-enters.
        {runId: "01PARKEDSTALE00000000000000", workflowSlug: "develop", status: "succeeded", title: "the stale parked re-entry", pullRequest: null, claimedItem: "denkhaus/work#6", project: "fabro", completedAt: "2026-11-20T10:00:00Z"}
        {runId: "01PARKEDFRESH00000000000000", workflowSlug: "develop", status: "succeeded", title: "the fresh parked re-entry", pullRequest: null, claimedItem: "denkhaus/work#7", project: "fabro", completedAt: "2026-11-20T10:00:00Z"}
        {runId: "01HUMANNEEDED00000000000000A", workflowSlug: "develop", status: "human_needed", title: "the deadlock ask", pullRequest: {owner: "denkhaus", repo: "fabro", number: 503}, claimedItem: "denkhaus/work#3", project: "fabro"}
        {runId: "01DRAINEDRUN0000000000000000", workflowSlug: "develop", status: "succeeded", title: "the drained lane pass", pullRequest: null, claimedItem: null, project: null}
        # work#1419: the backlog shape — the planner's already-landed
        # evidence note on a NATURAL completion (the terminal kind never
        # flipped), a claim to pin, no pull request.
        {runId: "01ALREADYLANDED000000000000A", workflowSlug: "develop", status: "succeeded", title: "the already-landed completion", pullRequest: null, claimedItem: "denkhaus/work#4", project: "fabro"}
        # work#1419: the note outranks the painpoint — a painpoint-carrying
        # already-landed run parks too (the note IS the verdict).
        {runId: "01LANDEDWITHPAIN000000000000B", workflowSlug: "develop", status: "succeeded", title: "already landed with a painpoint", pullRequest: null, claimedItem: null, project: null}
        # work#1775: the deferred-bearing run — otherwise trivial, its
        # observations carry ONLY a deferred record; the fast path must
        # mark it directly (deferred never forces the agent pass).
        {runId: "01DEFERREDBEARING00000000000", workflowSlug: "develop", status: "succeeded", title: "run with only a deferred record", pullRequest: {owner: "denkhaus", repo: "fabro", number: 504}, claimedItem: null, project: null}
        {runId: "01SMOKERUN000000000000000000", workflowSlug: "smoke", status: "succeeded", title: "another workflow's run", claimedItem: null, project: null}
        {runId: "01LIVERUN00000000000000000000", workflowSlug: "develop", status: "running", title: "still going", claimedItem: null, project: null}
    ],
    marks: [
        {runId: "01PARKEDRUN00000000000000000", field: "merge", verdict: "parked", byRun: "01PREVPASS0000000000000000"}
        {runId: "01PARKEDSTALE00000000000000", field: "merge", verdict: "parked", byRun: "01PREVPASS0000000000000000"}
        {runId: "01PARKEDFRESH00000000000000", field: "merge", verdict: "parked", byRun: "01PREVPASS0000000000000000"}
    ],
    observations: [
        # 01TRIVIALPR: one NOTE (visible patch) — notes never trigger.
        {runId: "01TRIVIALPR00000000000000000", seq: 1, category: "note", text: "fact=patch-visibility verdict=visible base=abc1234 item=denkhaus/work#1"}
        # work#1419 negative arm: a PROSE mention of an already-landed
        # fix is not the planner's evidence note — the mandated prefix
        # is the trigger, this run stays trivial (enabled).
        {runId: "01TRIVIALPR00000000000000000", seq: 2, category: "note", text: "the analyst suspected the fix had already landed, but the claim predates it"}
        # 01PAINPOINT: the SAME visibility painpoint twice (an engine
        # retry re-recorded the first fact — the head collapses it) plus
        # a distinct Dockerfile-touch painpoint: TWO distinct painpoints.
        {runId: "01PAINPoinTRUN000000000000000", seq: 1, category: "painpoint", text: "fact=patch-visibility verdict=not-visible base=abc1234 item=denkhaus/work#2"}
        {runId: "01PAINPoinTRUN000000000000000", seq: 2, category: "painpoint", text: "fact=patch-visibility verdict=not-visible base=abc1234 item=denkhaus/work#2"}
        {runId: "01PAINPoinTRUN000000000000000", seq: 3, category: "painpoint", text: "fact=dockerfile-touch paths=.fabro/Dockerfile.toolchain"}
        # work#1775: the deferred-bearing run's record — postponed
        # follow-on work, not run friction; it must NOT force the
        # agent pass (no packet, the trivial mark applies).
        {runId: "01DEFERREDBEARING00000000000", seq: 1, category: "deferred", text: "deferred: bump the toolchain image after the release\nwindows stay open"}
        # 01PARKED: the prior pass's fork context rides observations.
        {runId: "01PARKEDRUN00000000000000000", seq: 1, category: "note", text: "parked-fork: should the residual file as unfinished or exempt?"}
        # work#1523: the gated re-entries carry their fork questions too.
        {runId: "01PARKEDSTALE00000000000000", seq: 1, category: "note", text: "parked-fork: the stale question still stands unanswered"}
        {runId: "01PARKEDFRESH00000000000000", seq: 1, category: "note", text: "parked-fork: the operator answered on the item"}
        # 01DRAINED (#1144/#1146): the start stage's routed marker — a
        # NOTE whose machine head's fact names the class; the fast path
        # routes it to the agent pass without any painpoint existing.
        {runId: "01DRAINEDRUN0000000000000000", seq: 1, category: "note", text: "fact=lane-drained lane=develop\nthe develop lane holds no open item; no claim attempted"}
        # work#1419: the planner's already-landed evidence notes — the
        # mandated prefix (item key, fix sha, per-criterion status, the
        # residual). Both runs park with the claim pinned; the park must
        # carry the note VERBATIM (the pin below reads the same consts).
        {runId: "01ALREADYLANDED000000000000A", seq: 1, category: "note", text: $LANDED_NOTE_A}
        {runId: "01LANDEDWITHPAIN000000000000B", seq: 1, category: "painpoint", text: "fact=patch-visibility verdict=not-visible base=abc1234"}
        {runId: "01LANDEDWITHPAIN000000000000B", seq: 2, category: "note", text: $LANDED_NOTE_B}
    ],
    radius: {
        "denkhaus/work#2": [{itemKey: "denkhaus/work#3", title: "The radius blocker", state: "open"}]
    },
    # work#1854: the fresh re-entry's answer channel — the operator's
    # comment the pre-fetch must carry into the packet verbatim.
    comments: {
        "denkhaus/work#7": [{author: "the-operator", body: "the answer: republish the fork", createdAt: "2026-11-20T10:25:00Z"}]
    }
}
write-shim-state $state $SWEEP_FIXTURE

# --- The sweep drive (engine-mode argv; the routing envelope must land)
let sweep = (drive ($SCRIPTS_DIR | path join "fast-path.nu") $state [] $ADJUDICATOR_RUN)
if $sweep.exit_code != 0 {
    fail $"the sweep must exit 0: ($sweep.stderr | str substring 0..300)"
}
let envelope = (try { $sweep.stdout | lines | compact | where {|l| $l | str starts-with '{'} | last | from json } catch { null })
if $envelope == null {
    fail $"the sweep must print its routing envelope JSON: ($sweep.stdout | str substring 0..300)"
}
if ($envelope | get -o preferred_next_label) != "Runs pending adjudication" {
    fail $"non-trivial runs must route to the agent pass: ($envelope | to json -r)"
}
let adjudication = ($envelope.context_updates | get -o 'output.adjudication')
if $adjudication == null {
    fail $"the envelope must carry output.adjudication: ($envelope | to json -r)"
}

# The trivial mass: split by pull request, marked directly.
let marks = (open --raw $state | from json | get -o marks | default [])
let merge_marks = ($marks | where {|m| $m.field == "merge" and $m.byRun == $ADJUDICATOR_RUN})
let enabled = ($merge_marks | where {|m| $m.verdict == "enabled"})
if ($enabled | length) != 2 {
    fail $"the trivial pull-request run and the deferred-bearing run must be the enabled marks: ($merge_marks | to json -r)"
}
let enabled_ids = ($enabled | get runId | sort)
if $enabled_ids != ["01DEFERREDBEARING00000000000", "01TRIVIALPR00000000000000000"] {
    fail $"the enabled marks must be the trivial PR run and the deferred-bearing run: ($enabled_ids | to json -r)"
}
let refused = ($merge_marks | where {|m| $m.verdict == "refused"})
if ($refused | length) != 0 {
    fail $"the sweep fixture carries no item-less no-PR run that still refuses — the zero-work shape skips, the item-carrying failed lap is the only refuse class \(work#2171\): ($refused | to json -r)"
}
# work#2171: the zero-work shape — no claimed item, no pull request —
# skips: no mark (the refusal settled nothing but the queue read and
# released a claim that was never held) and no packet (the LLM pass
# judges content, never the mechanical shape).
if ("01TRIVIALNOPR0000000000000000" in ($marks | get -o runId | default [])) {
    fail "the zero-work run must never be marked — the refuse-for-nothing arm retired (work#2171)"
}
if ("01TRIVIALNOPR0000000000000000" in ($adjudication.packets | get -o run_id | default [])) {
    fail "the zero-work run must never packet — the lane-backpressure echo packets retired (work#2171)"
}
if ($adjudication.skipped_zero_work | default []) != ["01TRIVIALNOPR0000000000000000"] {
    fail $"the envelope names the zero-work skips: ($adjudication | to json -r)"
}

# work#1775: the deferred-bearing run stays OUT of the forcing set —
# its only record is a deferred, and no packet may name it (the
# triager owns the deferred's disposition; the fast path marked it
# enabled directly, LLM-free).
let deferred_packets = ($adjudication.packets | where {|p| $p.run_id == "01DEFERREDBEARING00000000000"})
if ($deferred_packets | is-not-empty) {
    fail $"a deferred record must never force the agent pass — no packet for the deferred-bearing run: ($deferred_packets | to json -r)"
}

# work#1615: the packet-list contract — the sweep records ONE
# packets-emitted note (the reconcile stage's worklist) and only when
# packets exist.
let emitted = ((open --raw $state | from json | get -o observations | default [])
    | where {|o| $o.runId == $ADJUDICATOR_RUN and $o.category == "note"}
    | where {|o| $o.text =~ '^fact=packets-emitted runs='})
let expected_packets = ($adjudication.packets | get run_id | str join ',')
if ($emitted | length) != 1 {
    fail $"exactly one packets-emitted note expected: ($emitted | to json -r)"
}
if $emitted.0.text != $"fact=packets-emitted runs=($expected_packets)" {
    fail $"the note must name the packet runs verbatim: ($emitted.0.text)"
}

# work#1072: the human_needed run parks DIRECTLY, LLM-free — the exit
# itself means a human decision pends. It carries a pull request and an
# empty radius: neither the PR split nor any fact read may run — the
# terminal kind alone routes.
let parked_human = ($merge_marks | where {|m| $m.verdict == "parked" and $m.runId == "01HUMANNEEDED00000000000000A"})
if ($parked_human | length) != 1 {
    fail $"the human_needed run must be parked directly by the sweep: ($merge_marks | to json -r)"
}
if ($adjudication.parked_human_needed | default []) != ["01HUMANNEEDED00000000000000A"] {
    fail $"the envelope names the human-needed parking: ($adjudication | to json -r)"
}

# The packets: painpoint run, parked run (fresh item), routed-note run,
# and the freshly-answered parked re-entry — never the trivial pair,
# never the stale gated re-entry, never the smoke workflow's run, never
# the live run.
let packets = ($adjudication | get -o packets | default [])
let packet_ids = ($packets | get run_id)
if ($packets | length) != 4 {
    fail $"exactly the painpoint, parked, routed-note, and fresh-re-entry runs become packets: ($packet_ids | to json -r)"
}

# --- work#1523: the parked re-entry gate ---------------------------------
# A parked run with a claimed item re-enters ONLY when the item moved
# after the run completed (the operator's answer is the expected
# mover). A re-park writes run observations, never the item, so the
# gate cannot feed itself — the loop starves at the source.
if ($adjudication.parked_waiting | default []) != ["01PARKEDSTALE00000000000000"] {
    fail $"the stale re-entry must wait, not packet: ($adjudication | to json -r)"
}
# --- work#1953: the parked sweep surface — every parked entry the queue
# holds (gated AND re-entered alike) rides the adjudication record with
# the claim's item/project and the shape signal (the planner's
# already-landed note), for the settle stage's stale-park sweep. The
# direct parks (human-needed, already-landed) were PENDING at read time
# and join NEXT lap's sweep, never this one.
let sweep_entries = ($adjudication | get -o parked_sweep | default [])
let sweep_ids = ($sweep_entries | get run_id)
if $sweep_ids != ["01PARKEDRUN00000000000000000", "01PARKEDSTALE00000000000000", "01PARKEDFRESH00000000000000"] {
    fail $"the parked sweep surface covers every parked queue entry in queue order: ($sweep_ids | to json -r)"
}
let stale_entry = ($sweep_entries | where {|e| $e.run_id == "01PARKEDSTALE00000000000000"} | get 0)
if ($stale_entry.work_item != "denkhaus/work#6") or ($stale_entry.project != "fabro") {
    fail $"a sweep entry carries the claim's item and project \(work#2171: the already-landed signal left the surface with the triage arm\): ($stale_entry | to json -r)"
}
# The gated park's observations were read for the shape signal (the
# already-landed note is the planner's park-cause record).
let gated_reads = ((open --raw $state | from json | get -o log | default [] | where {|l|
    (($l.argv | get -o 0 | default '') == 'observation') and (($l.argv | get -o 1 | default '') == 'list')
} | where {|l| (($l.flags?.run_id? | default '') == "01PARKEDSTALE00000000000000")}))
if ($gated_reads | length) != 1 {
    fail $"the gated parked run's observations are read once for the shape signal: ($gated_reads | to json -r)"
}
if ("01PARKEDSTALE00000000000000" in $packet_ids) {
    fail "the stale parked re-entry must never packet without fresh item movement (work#1523)"
}
let fresh_packet = ($packets | where {|p| $p.run_id == "01PARKEDFRESH00000000000000"} | get -o 0 | default null)
if $fresh_packet == null {
    fail "the freshly answered parked re-entry must re-enter for re-adjudication"
}
# The gate read the claimed item of every parked candidate, with the
# entry's own project (work#1113 extends to the show read).
let show_log = (open --raw $state | from json | get -o log | default [] | where {|l|
    (($l.argv | get -o 0 | default '') == 'work') and (($l.argv | get -o 1 | default '') == 'show')
})
if ($show_log | length) != 3 {
    fail $"every item-carrying parked candidate gets exactly one show read: ($show_log | to json -r)"
}
if (($show_log | where {|l| $l.flags?.project? != "fabro"}) | length) != 0 {
    fail $"the show read must carry the entry's project: ($show_log | to json -r)"
}

# --- work#1854: the answer channel rides the parked re-entry packet ---
# Every fresh re-entry packet carries the PRE-FETCHED comments — the
# operator's answer verbatim — so the agent pass never needs the live
# comments door (the 30s-timeout blind re-park). Both fresh parked
# re-entries pre-fetch (the plain parked run's channel is empty: []),
# a pending-escalation packet carries null (no answer is expected on
# it), and the pre-fetch read the entry's own project.
if $fresh_packet.comments != [{author: "the-operator", body: "the answer: republish the fork", createdAt: "2026-11-20T10:25:00Z"}] {
    fail $"the fresh re-entry packet must carry the pre-fetched answer channel verbatim: ($fresh_packet | to json -r)"
}
let comments_log = (open --raw $state | from json | get -o log | default [] | where {|l|
    (($l.argv | get -o 0 | default '') == 'work') and (($l.argv | get -o 1 | default '') == 'comments')
})
let comments_keys = ($comments_log | each {|l| $l.argv | last})
if $comments_keys != ["denkhaus/work#2", "denkhaus/work#7"] {
    fail $"exactly the two fresh re-entries' comments are pre-fetched, once each: ($comments_log | to json -r)"
}
if (($comments_log | where {|l| $l.flags?.project? != "fabro"}) | length) != 0 {
    fail $"the comments pre-fetch must carry the entry's project: ($comments_log | to json -r)"
}

# work#1419: the already-landed completions park DIRECTLY, LLM-free —
# the planner's evidence note IS the verdict. The claim holds (no
# refused mark: the reconciler releases a refusal back into the queue —
# the work#1300 burn), and the runs never packet (a judgment pass would
# re-prove nothing). The painpoint-carrying one parks too: the note
# outranks the escalation.
let landed_ids = ["01ALREADYLANDED000000000000A" "01LANDEDWITHPAIN000000000000B"]
for landed in $landed_ids {
    let parks = ($merge_marks | where {|m| $m.runId == $landed})
    if ($parks | length) != 1 or $parks.0.verdict != "parked" {
        fail $"the already-landed run ($landed) must park with the claim pinned: ($merge_marks | to json -r)"
    }
    if ($landed in ($refused | get -o runId | default [])) {
        fail $"the already-landed run ($landed) must never be refused — the refusal releases the claim (work#1419)"
    }
    if ($landed in $packet_ids) {
        fail $"the already-landed run ($landed) must never packet — the note is the verdict, no judgment needed"
    }
}
if ($adjudication.parked_already_landed | default []) != $landed_ids {
    fail $"the envelope names the already-landed parking: ($adjudication | to json -r)"
}
# The prefix discipline: the prose mention on the trivial run never
# parks — the mandated `already landed:` prefix is the trigger.
if ("01TRIVIALPR00000000000000000" in ($adjudication.parked_already_landed | default [])) {
    fail "a prose mention of an already-landed fix must never park — the prefix is the trigger (work#1419)"
}

# --- work#1419 fold: the park carries the note VERBATIM ------------------
# The bare-enum park reproduces "No reason was recorded." in a new
# costume (the code-review fold on work#1419). The noted parks must
# carry their matched evidence note verbatim as the verdict rationale:
# one observation record with the work#1409 `verdict: ` machine head
# (the channel the verdict-note cleanup already dispositions), the
# matched note byte-for-byte as the tail. The mark argv itself keeps
# the door's bare grammar — the mark door has no note transport
# (verified against the real parser's help and the OpenAPI mark
# request: {field, verdict} only).
let log = (open --raw $state | from json | get -o log | default [])
let rationales = ($log | where {|l|
    ($l.flags?.category? == "note") and (($l.argv | get -o 0 | default '') == 'observation') and (($l.argv | get -o 1 | default '') == 'record')
})
for landed in $landed_ids {
    let note = (if $landed == "01ALREADYLANDED000000000000A" { $LANDED_NOTE_A } else { $LANDED_NOTE_B })
    let want = ('verdict: ' + $landed + ' merge=parked — ' + $note)
    let hits = ($rationales | where {|l| ($l.flags?.text? | default '') == $want })
    if ($hits | length) != 1 {
        fail $"the park of ($landed) must carry its evidence note verbatim as exactly one verdict-rationale record \(wanted: ($want)\): got ($rationales | to json -r)"
    }
}
# The human_needed park derives its why from the queue entry's
# lifecycle error/reason (work#1418 projection). The shim's queue shape
# carries none, so this fixture run must stay a BARE park — never
# invented prose.
let human_rationales = ($rationales | where {|l| ($l.flags?.text? | default '') =~ '01HUMANNEEDED' })
if ($human_rationales | is-not-empty) {
    fail $"a human_needed park with no derivable reason must stay bare — never invent prose: ($human_rationales | to json -r)"
}
# Backward compatibility: every mark argv stays byte-identical to the
# old door shape — the shim's log binds declared flags into `flags`, so
# the rest argv is exactly [run mark <id> <field>=<verdict>]: no note
# token, nothing else (the merger and closing-pass callers never pass a
# note and must be unaffected).
let mark_calls = ($log | where {|l|
    (($l.argv | get -o 0 | default '') == 'run') and (($l.argv | get -o 1 | default '') == 'mark')
})
if ($mark_calls | length) != 5 {
    fail $"exactly the five sweep marks must ride the log \(two enabled — the trivial PR run and the deferred-bearing one \(work#1775\) — three parks; the zero-work shape marks nothing, work#2171\): ($mark_calls | to json -r)"
}
for call in $mark_calls {
    if ($call.argv | length) != 4 {
        fail $"the mark argv must stay the bare door shape — no note transport: ($call.argv | str join ' ')"
    }
    let pair = ($call.argv | get 3)
    let parts = ($pair | split row '=')
    let field = ($parts | get -o 0 | default '')
    let verdict = ($parts | get -o 1 | default '')
    if ($parts | length) != 2 or not (($field in ['merge' 'closable']) and ($verdict in ['enabled' 'refused' 'parked' 'verified'])) {
        fail $"the mark argv's field=verdict pair drifted: ($call.argv | str join ' ')"
    }
}
# #1146 (routed notes supersede stage-C decision 5): the lane-drained
# NOTE escalates the run to the agent pass — no painpoint exists, the
# radius is empty, and the run must NOT be trivially refused: the
# deterministic marker is the whole trigger.
let drained_marks = ($merge_marks | where {|m| $m.runId == "01DRAINEDRUN0000000000000000"})
if ($drained_marks | length) != 0 {
    fail $"a routed-note run must never be trivially marked: ($drained_marks | to json -r)"
}
let drained_packet = ($packets | where {|p| $p.run_id == "01DRAINEDRUN0000000000000000"} | get -o 0 | default null)
if $drained_packet == null { fail "the routed-note run must route to the agent pass" }
if not (($drained_packet.routed_notes | default []) | any {|n| $n | str starts-with "fact=lane-drained"}) {
    fail $"the packet carries the routed marker as its trigger: ($drained_packet | to json -r)"
}
# work#1113: the radius read uses the ENTRY's project, never a hardcoded
# one — the painpoint run's claim rides a different project (fabro-test)
# and the shim's argv log must name it.
let radius_log = (open --raw $state | from json | get -o log | default [] | where {|l|
    ($l.argv | str join ' ') =~ 'radius'
})
let painpoint_radius = ($radius_log | where {|l| ($l.argv | str join ' ') =~ 'denkhaus/work#2' and $l.flags?.project? == "fabro-test"} | get -o 0 | default null)
if $painpoint_radius == null {
    fail $"the radius read must carry the entry's own project fabro-test, not a hardcode: ($radius_log | to json -r)"
}
let painpoint_packet = ($packets | where {|p| $p.run_id == "01PAINPoinTRUN000000000000000"} | get -o 0 | default null)
if $painpoint_packet == null { fail "the painpoint run must route to the agent pass" }
if ($painpoint_packet.painpoints | length) != 2 {
    fail $"the duplicate fact head must collapse to TWO distinct painpoints: ($painpoint_packet.painpoints | to json -r)"
}
if $painpoint_packet.work_item != "denkhaus/work#2" {
    fail $"the packet carries the claimed work item: ($painpoint_packet | to json -r)"
}
if $painpoint_packet.radius_items != 1 {
    fail $"the packet carries the open radius count: ($painpoint_packet | to json -r)"
}
if $painpoint_packet.comments != null {
    fail $"a pending-escalation packet carries comments: null — no answer is expected on it: ($painpoint_packet | to json -r)"
}
if not $painpoint_packet.has_pull_request { fail "the packet carries the pull-request state" }
let parked_packet = ($packets | where {|p| $p.run_id == "01PARKEDRUN00000000000000000"} | get -o 0 | default null)
if $parked_packet == null { fail "the parked run must re-enter as a packet" }
if $parked_packet.verdict != "parked" {
    fail $"the parked packet names its escalation state: ($parked_packet | to json -r)"
}
if $parked_packet.comments != [] {
    fail $"an empty answer channel rides the packet as an empty list — a success read, never a null pre-fetch: ($parked_packet | to json -r)"
}
# #1146: unclassified notes ride the packet context — the agent pass
# reads them whenever it runs; they never trigger anything themselves
# (the TRIVIALPR note above stays the standing negative arm).
if not (($parked_packet.notes | default []) | any {|n| $n | str contains "parked-fork"}) {
    fail $"unclassified notes join the packet context: ($parked_packet | to json -r)"
}
# The fast path never re-marks a parked run (the agent pass owns it).
if (($merge_marks | where {|m| $m.runId == "01PARKEDRUN00000000000000000"}) | length) != 0 {
    fail "the fast path must not re-mark a parked run"
}
# The workflow filter kept the smoke run out; the live run never queued.
if ("01SMOKERUN000000000000000000" in $packet_ids) { fail "the smoke workflow's run leaked through the filter" }
if ("01LIVERUN00000000000000000000" in ($marks | get runId)) { fail "a live run was marked" }

# --- work#1854 soft arm: a failed comments door degrades, never dies --
# The pre-fetch exists BECAUSE the door can be slow: a failing comments
# read (the shim's commentsFail key) must leave the sweep green, the
# packet served, and the packet's comments null — the agent falls back
# to the live door.
let soft_state = (mktemp -t adjudicator-fast-path-soft.XXXXXX.json)
write-shim-state $soft_state ($SWEEP_FIXTURE | insert commentsFail ["denkhaus/work#7"])
let soft = (drive ($SCRIPTS_DIR | path join "fast-path.nu") $soft_state [] $ADJUDICATOR_RUN)
if $soft.exit_code != 0 {
    fail $"a failed comments pre-fetch must never fail the sweep: exit ($soft.exit_code): ($soft.stderr | str substring 0..300)"
}
if not ($soft.stderr | str contains "comments pre-fetch failed") {
    fail $"the soft degradation must name the failed pre-fetch: ($soft.stderr | str substring 0..300)"
}
let soft_envelope = (try { $soft.stdout | lines | compact | where {|l| $l | str starts-with '{'} | last | from json } catch { null })
let soft_adjudication = ($soft_envelope | get -o context_updates | default {} | get -o 'output.adjudication' | default null)
if $soft_adjudication == null {
    fail $"the soft lap still carries the adjudication record: ($soft.stdout | str substring 0..300)"
}
let soft_fresh = ($soft_adjudication | get -o packets | default [] | where {|p| $p.run_id == "01PARKEDFRESH00000000000000"} | get -o 0 | default null)
if $soft_fresh == null {
    fail "the soft lap still serves the fresh re-entry as a packet"
}
if $soft_fresh.comments != null {
    fail $"a failed pre-fetch rides the packet as comments: null \(the live door is the fallback\): ($soft_fresh | to json -r)"
}
rm -f $soft_state

# --- The empty-worklist drive: everything the fast path marks is
# settled; the packets' runs stay queued (the agent pass owns them), so
# the label stays non-empty — but a state with NO queued runs routes
# "Queue empty".
let empty_state = (mktemp -t adjudicator-empty.XXXXXX.json)
write-shim-state $empty_state {items: [], claims: [], nextKey: 9000, log: [], runs: [], marks: [], observations: [], radius: {}}
let empty_run = (drive ($SCRIPTS_DIR | path join "fast-path.nu") $empty_state)
if $empty_run.exit_code != 0 {
    fail $"the empty sweep must exit 0: ($empty_run.stderr | str substring 0..240)"
}
if not ($empty_run.stdout | str contains '"Queue empty"') {
    fail $"an empty worklist must route Queue empty: ($empty_run.stdout | str substring 0..240)"
}

# --- work#1953: the parked-only queue. A queue holding ONLY gated
# parked runs (the pre-settle-era orphan shape — no packets, nothing for
# the agent pass) routes the sweep label, never "Queue empty": the
# settle stage must see the parks. The gated shape here is a REAL
# question (a policy fork): since work#1968 the already-landed park is
# the one ungated re-entry (its own arm below).
let parked_only_state = (mktemp -t adjudicator-parked-only.XXXXXX.json)
write-shim-state $parked_only_state {
    items: [
        {itemKey: "denkhaus/work#6", title: "The stale fork", body: "the item body", state: "open", labels: [], updatedAt: "2026-11-20T09:00:00Z"}
    ],
    claims: [], nextKey: 9002, log: [],
    runs: [
        {runId: "01GATEDLANDED0000000000000", workflowSlug: "develop", status: "succeeded", title: "the gated policy-fork park", pullRequest: null, claimedItem: "denkhaus/work#6", project: "fabro", completedAt: "2026-11-20T10:00:00Z"}
    ],
    marks: [
        {runId: "01GATEDLANDED0000000000000", field: "merge", verdict: "parked", byRun: "01PREVPASS0000000000000000"}
    ],
    observations: [
        {runId: "01GATEDLANDED0000000000000", seq: 1, category: "note", text: "parked-fork: should the residual file as unfinished or exempt?"}
    ],
    radius: {}
}
let parked_only = (drive ($SCRIPTS_DIR | path join "fast-path.nu") $parked_only_state [] $ADJUDICATOR_RUN)
if $parked_only.exit_code != 0 {
    fail $"the parked-only sweep must exit 0: ($parked_only.stderr | str substring 0..300)"
}
if not ($parked_only.stdout | str contains '"Parks pending sweep"') {
    fail $"a parked-only queue routes the sweep label, never Queue empty: ($parked_only.stdout | str substring 0..240)"
}
let parked_only_envelope = (try { $parked_only.stdout | lines | compact | where {|l| $l | str starts-with '{'} | last | from json } catch { null })
let parked_only_record = ($parked_only_envelope | get -o context_updates | default {} | get -o "output.adjudication" | default null)
if $parked_only_record == null {
    fail "the parked-only lap carries the adjudication record for the settle stage"
}
if ($parked_only_record | get -o packets | default []) != [] {
    fail $"the parked-only lap serves no packets: ($parked_only_record | to json -r)"
}
if ($parked_only_record | get -o parked_sweep | default []) != [{run_id: "01GATEDLANDED0000000000000", work_item: "denkhaus/work#6", project: "fabro"}] {
    fail $"the gated park rides the sweep surface with its claim \(work#2171: no shape signal\): ($parked_only_record | to json -r)"
}
# The fast path never re-marks a parked run (the settle stage owns the
# stale-park sweep).
let parked_only_marks = (open --raw $parked_only_state | from json | get -o marks | default [])
if ((($parked_only_marks | where {|m| $m.byRun == $ADJUDICATOR_RUN}) | length) != 0) {
    fail $"the fast path marks nothing on a parked-only queue: ($parked_only_marks | to json -r)"
}
rm -f $parked_only_state

# --- work#1968: the already-landed park re-enters UNGATED. The same
# gated shape (the item never moved after the run completed) with the
# planner's already-landed note becomes a PACKET — whether something
# really landed is an agent step (the blocked review), never a gate.
# The re-entry is bounded by the review: merge=verified settles the run
# and it leaves the queue.
let landed_reentry_state = (mktemp -t adjudicator-landed-reentry.XXXXXX.json)
write-shim-state $landed_reentry_state {
    items: [
        {itemKey: "denkhaus/work#6", title: "The landed item", body: "the item body", state: "open", labels: [], updatedAt: "2026-11-20T09:00:00Z"}
    ],
    claims: [], nextKey: 9003, log: [],
    runs: [
        {runId: "01GATEDLANDED0000000000000", workflowSlug: "develop", status: "succeeded", title: "the gated already-landed park", pullRequest: null, claimedItem: "denkhaus/work#6", project: "fabro", completedAt: "2026-11-20T10:00:00Z"}
    ],
    marks: [
        {runId: "01GATEDLANDED0000000000000", field: "merge", verdict: "parked", byRun: "01PREVPASS0000000000000000"}
    ],
    observations: [
        {runId: "01GATEDLANDED0000000000000", seq: 1, category: "note", text: "already landed: denkhaus/work#6 — fix in 0a07bacd9; per criterion: c1 PASS; residual: none"}
    ],
    radius: {}
}
let landed_reentry = (drive ($SCRIPTS_DIR | path join "fast-path.nu") $landed_reentry_state [] $ADJUDICATOR_RUN)
if $landed_reentry.exit_code != 0 {
    fail $"the already-landed re-entry sweep must exit 0: ($landed_reentry.stderr | str substring 0..300)"
}
if not ($landed_reentry.stdout | str contains '"Runs pending adjudication"') {
    fail $"an already-landed park re-enters the agent pass, never the sweep-only label: ($landed_reentry.stdout | str substring 0..240)"
}
let landed_reentry_envelope = (try { $landed_reentry.stdout | lines | compact | where {|l| $l | str starts-with '{'} | last | from json } catch { null })
let landed_packets = ($landed_reentry_envelope | get -o context_updates | default {} | get -o "output.adjudication" | default {} | get -o packets | default [])
if ($landed_packets | get -o run_id | default []) != ["01GATEDLANDED0000000000000"] {
    fail $"the already-landed park becomes the lap's packet: ($landed_packets | to json -r)"
}
if ($landed_packets.0.verdict | default '') != "parked" {
    fail $"the re-entry packet names its parked verdict state: ($landed_packets.0 | to json -r)"
}
rm -f $landed_reentry_state

# --- work#2163: the verification-only park. The live 2026-12-15 shape
# (runs 01M9VCHQ5YV49G656JPE90AA80 and 01M9V0H93CC74JZ0B5AX8EGYFW on
# denkhaus/work#2095, 01M9VA8FJNZ9B1PXXD278CWTJQ and
# 01M9V284XWS4P2CAZ7F38YBC0A on #1696): a develop run the planner
# routed "Verification-only" (work#1994 — the item's criteria are met
# by pre-existing tree state, no referencing commit) stands
# blocked(parked) carrying the criteria-met note, and the fast path's
# trivial mass REFUSED it: the refusal released the pinned claim,
# settled the verdict, and left the park standing outside every queue
# (the plain merge anti-join hides a settled park; the closing
# worklists read enabled/verified only; the settle sweeps guard on the
# item's closed state). LAP 1 (verdict-less entries): the new arm
# parks the note-carrying run LLM-free with the note VERBATIM as the
# rationale — the claim stays pinned (no refused mark) — while the
# prefix discipline keeps the prose-mention control trivial. LAP 2:
# the park re-enters UNGATED (the work#1968 mirror — the note is
# EVIDENCE for the agent pass's blocked review, never the verdict, and
# a stale item must not starve it), while the policy-fork park WITHOUT
# the evidence token stays gated. The chain then runs as pinned for
# the already-landed shape: the blocked review's merge=verified
# settles the park, the closing pass closes the item, the claim lands,
# and the park resolves off the blocked column.
const VERIF_ONLY_NOTE = 'criteria met, no fix commit: denkhaus/work#8; per criterion: "the vendor pins verify": PASS — test names grep green in the tree (landed in commit 1d26014b5); residual: none'
const verif_fixture = {
    items: [
        {itemKey: "denkhaus/work#8", title: "The criteria-met item", body: "the item body", state: "open", labels: [], updatedAt: "2026-12-15T08:00:00Z"}
        {itemKey: "denkhaus/work#9", title: "The prose-mention item", body: "the item body", state: "open", labels: []}
        {itemKey: "denkhaus/work#10", title: "The policy fork", body: "the item body", state: "open", labels: [], updatedAt: "2026-12-15T08:00:00Z"}
    ],
    claims: [
        {claimId: "c2163", itemKey: "denkhaus/work#8", runId: "01VERIFONLYPARK00000000", lane: "develop", state: "granted", projectId: "fabro"}
    ],
    nextKey: 9400, log: [],
    runs: [
        # LAP 1: the verdict-less finished park carrying the planner's
        # verification-only evidence note — the exact production shape.
        {runId: "01VERIFONLYPARK00000000", workflowSlug: "develop", status: "blocked", blockedReason: "parked", title: "the verification-only park", pullRequest: null, claimedItem: "denkhaus/work#8", project: "fabro", completedAt: "2026-12-15T09:00:00Z"}
        # The CONTROL: the trivial shape whose note only MENTIONS the
        # token mid-prose — the prefix is the trigger, the run stays
        # trivial (enabled).
        {runId: "01VERIFPROSE000000000000", workflowSlug: "develop", status: "succeeded", title: "the prose-mention control", pullRequest: {owner: "denkhaus", repo: "fabro", number: 801}, claimedItem: "denkhaus/work#9", project: "fabro"}
        # The NEGATIVE re-entry arm: a parked policy fork WITHOUT the
        # evidence token — gated (the item never moved), never detected
        # by the new class.
        {runId: "01POLICYFORKPARK00000000", workflowSlug: "develop", status: "blocked", blockedReason: "parked", title: "the gated policy fork", pullRequest: null, claimedItem: "denkhaus/work#10", project: "fabro", completedAt: "2026-12-15T09:00:00Z"}
    ],
    marks: [
        {runId: "01POLICYFORKPARK00000000", field: "merge", verdict: "parked", byRun: "01PREVPASS0000000000000000"}
    ],
    observations: [
        {runId: "01VERIFONLYPARK00000000", seq: 1, category: "note", text: $VERIF_ONLY_NOTE}
        {runId: "01VERIFPROSE000000000000", seq: 1, category: "note", text: "the operator asked whether criteria met, no fix commit applies — it does not, the fix is missing"}
        {runId: "01POLICYFORKPARK00000000", seq: 1, category: "note", text: "parked-fork: should the residual file as unfinished or exempt?"}
    ],
    radius: {}
}
let verif_state = (mktemp -t adjudicator-verif-only.XXXXXX.json)
write-shim-state $verif_state $verif_fixture
let vlap1 = (drive-envelope ($SCRIPTS_DIR | path join "fast-path.nu") $verif_state [] $ADJUDICATOR_RUN)
if $vlap1.exit_code != 0 {
    fail $"the verification-only lap 1 must exit 0: ($vlap1.stderr | str substring 0..300)"
}
let v1 = ($vlap1.envelope | get -o context_updates | default {} | get -o "output.adjudication" | default null)
if $v1 == null {
    fail $"lap 1 must carry output.adjudication: ($vlap1.envelope | to json -r)"
}
# LAP 1 routing: the direct parks are marks, not packets — the lap
# parks the evidence-carrying run, waits on the gated fork, enables
# the control. The parked-only sweep label rides the one queued park.
if ($vlap1.envelope | get -o preferred_next_label) != "Parks pending sweep" {
    fail $"lap 1 routes the sweep label — no packet exists yet: ($vlap1.envelope | to json -r)"
}
if ($v1 | get -o packets | default [] | get -o run_id | default []) != [] {
    fail $"lap 1 must packet nothing — the verification-only park parks directly: ($v1 | to json -r)"
}
if ($v1 | get -o parked_verification_only | default []) != ["01VERIFONLYPARK00000000"] {
    fail $"lap 1 must name the verification-only park: ($v1 | to json -r)"
}
if ($v1 | get -o parked_waiting | default []) != ["01POLICYFORKPARK00000000"] {
    fail $"the policy fork WITHOUT the evidence token stays gated — the new class must not catch it: ($v1 | to json -r)"
}
let v1_marks = ((open --raw $verif_state | from json | get -o marks | default []) | where {|m| $m.byRun == $ADJUDICATOR_RUN })
if (($v1_marks | where {|m| $m.runId == "01VERIFONLYPARK00000000" and $m.verdict == "parked"}) | length) != 1 {
    fail $"the verification-only park must park exactly once: ($v1_marks | to json -r)"
}
if (($v1_marks | where {|m| $m.verdict == "refused"}) | length) != 0 {
    fail $"no refused mark may ride the class — the refusal releases the pinned claim \(the production burn\): ($v1_marks | to json -r)"
}
if (($v1_marks | where {|m| $m.runId == "01VERIFPROSE000000000000" and $m.verdict == "enabled"}) | length) != 1 {
    fail $"the prose-mention control stays trivial \(enabled\) — the prefix is the trigger: ($v1_marks | to json -r)"
}
# The park carries the matched note VERBATIM as its rationale
# (the work#1419 fold — the operator reads the exact evidence).
let v1_log = (open --raw $verif_state | from json | get -o log | default [])
let want_vrationale = ('verdict: 01VERIFONLYPARK00000000 merge=parked — ' + $VERIF_ONLY_NOTE)
if ((($v1_log | where {|l| $l.flags?.category? == "note" and ($l.flags?.text? | default '') == $want_vrationale }) | length) != 1) {
    fail $"lap 1 must record the verification-only note verbatim as exactly one verdict-rationale record \(wanted: ($want_vrationale)\)"
}
# LAP 2: the park re-enters UNGATED (the work#1968 mirror) — the item
# never moved, the evidence re-entry rides the agent pass anyway.
let vlap2 = (drive-envelope ($SCRIPTS_DIR | path join "fast-path.nu") $verif_state [] $ADJUDICATOR_RUN)
if $vlap2.exit_code != 0 {
    fail $"the verification-only lap 2 must exit 0: ($vlap2.stderr | str substring 0..300)"
}
if ($vlap2.envelope | get -o preferred_next_label) != "Runs pending adjudication" {
    fail $"lap 2 must route the packet to the agent pass: ($vlap2.envelope | to json -r)"
}
let v2 = ($vlap2.envelope | get -o context_updates | default {} | get -o "output.adjudication" | default null)
let v2_packets = ($v2 | get -o packets | default [])
if (($v2_packets | get -o run_id | default []) != ["01VERIFONLYPARK00000000"]) {
    fail $"lap 2 must re-enter the verification-only park UNGATED as the lap's packet: ($v2_packets | to json -r)"
}
let v2_packet = ($v2_packets | get 0)
if ($v2_packet.verdict | default '') != "parked" or ($v2_packet.work_item | default '') != "denkhaus/work#8" {
    fail $"the re-entry packet names the park and its held claim's item: ($v2_packet | to json -r)"
}
if (not (($v2_packet.notes | default []) | any {|n| $n == $VERIF_ONLY_NOTE })) {
    fail $"the packet carries the evidence note in its context for the blocked review: ($v2_packet | to json -r)"
}
if ($v2 | get -o parked_waiting | default []) != ["01POLICYFORKPARK00000000"] {
    fail $"the evidence-less policy fork still waits in lap 2 — the new class never catches it: ($v2 | to json -r)"
}
if ($v2 | get -o parked_verification_only | default []) != [] {
    fail $"lap 2 parks nothing — a parked shape re-enters as a packet, never a second park: ($v2 | to json -r)"
}
if ((($v2 | get -o parked_sweep | default []) | where {|e| $e.run_id == "01VERIFONLYPARK00000000" }) | length) != 1 {
    fail $"the park rides the sweep surface with its claim: ($v2 | to json -r)"
}
# The fast path never re-marks a parked run: exactly one mark (lap 1's
# park) across both laps.
let v2_marks = ((open --raw $verif_state | from json | get -o marks | default []) | where {|m| $m.byRun == $ADJUDICATOR_RUN and $m.runId == "01VERIFONLYPARK00000000" })
if (($v2_marks | length) != 1) {
    fail $"the verification-only park carries exactly one mark across both laps: ($v2_marks | to json -r)"
}
# THE CHAIN (pinned for the already-landed shape, work#2155): the
# blocked review verifies the note's per-criterion evidence against
# the tree and the dispose stage writes merge=verified; the closing
# pass then closes the item, the claim lands, and the park resolves
# off the blocked column — the sweep drives the run-resolve door.
let verif_settle = (do {
    with-env (shim-env $SHIM $verif_state) {
        with-env {FABRO_RUN_ID: $ADJUDICATOR_RUN} {
            ^nu $SHIM run mark "01VERIFONLYPARK00000000" merge=verified --server "http://127.0.0.1:1"
        }
    }
} | complete)
if $verif_settle.exit_code != 0 {
    fail $"the blocked review's settle mark must record through the verdict door: ($verif_settle.stderr | str substring 0..300)"
}
let verif_closing = (drive-envelope ($SCRIPTS_DIR | path join "closing-pass.nu") $verif_state [] $ADJUDICATOR_RUN)
if $verif_closing.exit_code != 0 {
    fail $"the closing pass must land the verified park's item: ($verif_closing.stderr | str substring 0..300)"
}
let verif_rec = ($verif_closing.envelope | get -o context_updates | default {} | get -o "output.closing" | default null)
if ($verif_rec | get -o landed | default []) != ["denkhaus/work#8"] {
    fail $"the verified park's item closes on the verdict: ($verif_rec | to json -r)"
}
if ($verif_rec | get -o resolved_parks | default []) != ["01VERIFONLYPARK00000000"] {
    fail $"the verified park resolves off the blocked column — the claim landed, nothing holds it: ($verif_rec | to json -r)"
}
let verif_final = (open --raw $verif_state | from json)
let verif_item = ($verif_final | get -o items | default [] | where {|it| $it.itemKey == "denkhaus/work#8"} | get -o 0 | default {})
if ($verif_item | get -o state | default '') != "closed" {
    fail $"the item closed on the verdict: ($verif_final | get -o items | to json -r)"
}
let verif_status = ($verif_final | get -o runs | default [] | where {|r| $r.runId == "01VERIFONLYPARK00000000"} | get -o 0 | default {} | get -o status | default '')
if ($verif_status | str starts-with "blocked") {
    fail $"the settled park left the blocked column: ($verif_status)"
}
rm -f $verif_state

# --- work#2155: the blocked parks reach the sweep. The production
# shape of 2026-12-11: a develop run concluded blocked(parked) — the
# deadlock park — holding a granted claim on an item whose fix merged,
# its planner note carrying the `already landed:` evidence, and NO
# verdict. Before the queue admitted finished parks the worklist read
# 0 and each lap parked another run. LAP 1: the queue lists the park
# (claim or no claim alike), the already-landed arm parks it with the
# note as the rationale, the claim stays held (no refused mark). A
# park carrying a pull request never takes the LLM-free `enabled` (the
# merger's worklist keeps the terminal set) — it packets; a park
# without one refuses like every empty run; an active block never
# lists. LAP 2: the park re-enters UNGATED (work#1968) as a packet for
# the blocked review, whose merge=verified settles it — and the settle
# chain closes here (work#2165): the agent's verified verdict rides the
# verdict door, the closing pass closes the item and releases the
# claim, and the park resolves off the blocked column. No third lap: a
# settled run is out of the merge queue.
const BLOCKED_LANDED_NOTE = "already landed: denkhaus/work#9 — fix in 0a07bacd9; per criterion: c1 PASS (worktree); residual: none"
const blocked_fixture = {
    items: [
        {itemKey: "denkhaus/work#9", title: "The merged fix", body: "the item body", state: "open", labels: [], updatedAt: "2026-12-10T20:00:00Z"}
    ],
    # The held claim: `granted`, on the parked run — parked HOLDS the
    # claim until a verdict releases it.
    claims: [
        {claimId: "c2155", itemKey: "denkhaus/work#9", runId: "01BLOCKEDLANDED0000000000", lane: "develop", state: "granted", projectId: "fabro"}
    ],
    nextKey: 9100, log: [],
    runs: [
        {runId: "01BLOCKEDLANDED0000000000", workflowSlug: "develop", status: "blocked", blockedReason: "parked", title: "the parked run holding a claim", pullRequest: null, claimedItem: "denkhaus/work#9", project: "fabro", completedAt: "2026-12-10T23:00:00Z"}
        {runId: "01BLOCKEDWITHPR0000000000000", workflowSlug: "develop", status: "blocked", blockedReason: "parked", title: "the parked run carrying a pull request", pullRequest: {owner: "denkhaus", repo: "fabro", number: 701}, claimedItem: null, project: null}
        {runId: "01BLOCKEDNOPR000000000000000", workflowSlug: "develop", status: "blocked", blockedReason: "soft_stop", title: "the soft-stopped run, no claim", pullRequest: null, claimedItem: null, project: null}
        {runId: "01BLOCKEDACTIVE0000000000000", workflowSlug: "develop", status: "blocked", blockedReason: "human_input_required", title: "an active block waiting for an answer", pullRequest: {owner: "denkhaus", repo: "fabro", number: 702}, claimedItem: null, project: null}
    ],
    marks: [],
    observations: [
        {runId: "01BLOCKEDLANDED0000000000", seq: 1, category: "note", text: $BLOCKED_LANDED_NOTE}
    ],
    radius: {}
}
let blocked_state = (mktemp -t adjudicator-blocked-park.XXXXXX.json)
write-shim-state $blocked_state $blocked_fixture
let lap1 = (drive-envelope ($SCRIPTS_DIR | path join "fast-path.nu") $blocked_state [] $ADJUDICATOR_RUN)
if $lap1.exit_code != 0 {
    fail $"the blocked-park sweep must exit 0: ($lap1.stderr | str substring 0..300)"
}
let lap1_record = ($lap1.envelope | get -o context_updates | default {} | get -o "output.adjudication" | default null)
if $lap1_record == null {
    fail $"lap 1 must carry output.adjudication: ($lap1.envelope | to json -r)"
}
if ($lap1.envelope | get -o preferred_next_label) != "Runs pending adjudication" {
    fail $"the pull-request park routes the agent pass: ($lap1.envelope | to json -r)"
}
if ($lap1_record | get -o parked_already_landed | default []) != ["01BLOCKEDLANDED0000000000"] {
    fail $"lap 1 must park the already-landed blocked run: ($lap1_record | to json -r)"
}
# work#2171: the claim-less park without a pull request is the zero-work
# shape — skipped, never refused, never packeted. The backlog parks
# stand for the operator's doors.
if ($lap1_record | get -o marked_refused | default []) != [] {
    fail $"the refuse-for-nothing arm retired — the claim-less park without a pull request skips \(work#2171\): ($lap1_record | to json -r)"
}
if ($lap1_record | get -o skipped_zero_work | default []) != ["01BLOCKEDNOPR000000000000000"] {
    fail $"the zero-work skip is named on the record: ($lap1_record | to json -r)"
}
if ($lap1_record | get -o packets | default [] | get -o run_id | default []) != ["01BLOCKEDWITHPR0000000000000"] {
    fail $"only the pull-request park packets — the LLM-free enabled is never a park's: ($lap1_record | to json -r)"
}
let lap1_marks = ((open --raw $blocked_state | from json | get -o marks | default []) | where {|m| $m.byRun == $ADJUDICATOR_RUN })
if (($lap1_marks | where {|m| $m.verdict == "enabled"}) | length) != 0 {
    fail $"a finished park never takes the enabled mark — the merger's worklist would never list it: ($lap1_marks | to json -r)"
}
if (("01BLOCKEDACTIVE0000000000000" in ($lap1_marks | get -o runId | default [])) or ("01BLOCKEDACTIVE0000000000000" in ($lap1_record.parked_sweep | default [] | get -o run_id | default []))) {
    fail "an active block never reaches the sweep"
}
# The park carries the note VERBATIM as its rationale (the work#1419
# fold), and the claim was never refused.
let lap1_log = (open --raw $blocked_state | from json | get -o log | default [])
let want_rationale = 'verdict: 01BLOCKEDLANDED0000000000 merge=parked — ' + $BLOCKED_LANDED_NOTE
if ((($lap1_log | where {|l| $l.flags?.category? == "note" and ($l.flags?.text? | default '') == $want_rationale }) | length) != 1) {
    fail $"lap 1 must record the landed note verbatim as the park's rationale \(wanted: ($want_rationale)\)"
}
# LAP 2: the park carries merge=parked now — the ungated re-entry. The
# item never moved (the stale half of the work#1523 gate), the
# already-landed shape re-enters anyway.
let lap2 = (drive-envelope ($SCRIPTS_DIR | path join "fast-path.nu") $blocked_state [] $ADJUDICATOR_RUN)
if $lap2.exit_code != 0 {
    fail $"the blocked-park re-entry sweep must exit 0: ($lap2.stderr | str substring 0..300)"
}
let lap2_record = ($lap2.envelope | get -o context_updates | default {} | get -o "output.adjudication" | default null)
if $lap2_record == null {
    fail $"lap 2 must carry output.adjudication: ($lap2.envelope | to json -r)"
}
let lap2_packets = ($lap2_record | get -o packets | default [])
let landed_packet = ($lap2_packets | where {|p| $p.run_id == "01BLOCKEDLANDED0000000000"} | get -o 0 | default null)
if $landed_packet == null {
    fail $"lap 2 must re-enter the already-landed park as a packet for the blocked review: ($lap2_packets | to json -r)"
}
if $landed_packet.verdict != "parked" or $landed_packet.work_item != "denkhaus/work#9" {
    fail $"the re-entry packet names the park and its held claim's item: ($landed_packet | to json -r)"
}
if (($lap2_record | get -o parked_waiting | default []) | is-not-empty) {
    fail $"the already-landed park re-enters UNGATED \(work#1968\): ($lap2_record | to json -r)"
}
if (($lap2_record | get -o parked_sweep | default [] | where {|e| $e.run_id == "01BLOCKEDLANDED0000000000" }) | length) != 1 {
    fail $"the park rides the sweep surface with its claim: ($lap2_record | to json -r)"
}
# The skipped zero-work park stays queued (nothing settled it — the
# operator's doors own it) and never packets.
if (($lap2_record | get -o skipped_zero_work | default []) | is-empty) or ("01BLOCKEDNOPR000000000000000" in ($lap2_packets | get -o run_id | default [])) {
    fail "the skipped zero-work park neither packets nor resolves — it waits for the operator (work#2171)"
}
# The fast path never re-marks a parked run: exactly one mark (lap 1's
# park) across both laps.
let lap2_marks = ((open --raw $blocked_state | from json | get -o marks | default []) | where {|m| $m.byRun == $ADJUDICATOR_RUN })
if ((($lap2_marks | where {|m| $m.runId == "01BLOCKEDLANDED0000000000"}) | length) != 1) {
    fail $"the parked run carries exactly one mark across both laps: ($lap2_marks | to json -r)"
}

# --- work#2165: the settle closes the loop. Lap 2's packet is the agent
# pass's work: the blocked review verifies the planner's note against
# the tree and the agent's verdict choice is merge=verified, NEVER a
# repeated parked (the prompt and the verdict-tool pins teach the rule —
# the adjudicate-contract smoke owns those needles). The shim carries
# the mark exactly as fabro_run_mark would (the agent pass's writer run
# id rides the mark), the closing pass then reads the verified
# worklist, closes the item on the verdict (the claim lands through the
# door), and resolves the finished park off the blocked column. NO third
# lap: the verified verdict settles the run out of the merge queue, so
# the packet cannot re-serve.
let agent_settle = (do {
    with-env (shim-env $SHIM $blocked_state) {
        with-env {FABRO_RUN_ID: $ADJUDICATOR_RUN} {
            ^nu $SHIM run mark "01BLOCKEDLANDED0000000000" merge=verified --server "http://127.0.0.1:1"
        }
    }
} | complete)
if $agent_settle.exit_code != 0 {
    fail $"the agent pass's settle mark must record through the verdict door: ($agent_settle.stderr | str substring 0..300)"
}
let chain_marks = ((open --raw $blocked_state | from json | get -o marks | default []) | where {|m| $m.runId == "01BLOCKEDLANDED0000000000" })
if (($chain_marks | where {|m| $m.verdict == "parked"}) | length) != 1 {
    fail $"the fast path's lap-1 park is the run's ONLY parked mark — the agent never repeats it \(work#2165\): ($chain_marks | to json -r)"
}
if (($chain_marks | where {|m| $m.field == "merge" and $m.verdict == "verified" and $m.byRun == $ADJUDICATOR_RUN }) | length) != 1 {
    fail $"the agent pass settles the packet merge=verified: ($chain_marks | to json -r)"
}
let chain_closing = (drive-envelope ($SCRIPTS_DIR | path join "closing-pass.nu") $blocked_state [] $ADJUDICATOR_RUN)
if $chain_closing.exit_code != 0 {
    fail $"the closing pass must land the settled park's item: ($chain_closing.stderr | str substring 0..300)"
}
let chain_rec = ($chain_closing.envelope | get -o context_updates | default {} | get -o "output.closing" | default null)
if ($chain_rec | get -o landed | default []) != ["denkhaus/work#9"] {
    fail $"the settled park's item closes on the verdict: ($chain_rec | to json -r)"
}
if ($chain_rec | get -o resolved_parks | default []) != ["01BLOCKEDLANDED0000000000"] {
    fail $"the settled park resolves off the blocked column — the claim landed, nothing holds it: ($chain_rec | to json -r)"
}
let chain_state = (open --raw $blocked_state | from json)
let chain_item = ($chain_state | get -o items | default [] | where {|it| $it.itemKey == "denkhaus/work#9"} | get -o 0 | default {})
if ($chain_item | get -o state | default '') != "closed" {
    fail $"the item closed on the verdict: ($chain_state | get -o items | to json -r)"
}
let chain_status = ($chain_state | get -o runs | default [] | where {|r| $r.runId == "01BLOCKEDLANDED0000000000"} | get -o 0 | default {} | get -o status | default '')
if ($chain_status | str starts-with "blocked") {
    fail $"the settled park left the blocked column: ($chain_status)"
}
rm -f $blocked_state

# --- work#2171: the zero-work packet class retires. The production
# shape of the 2026-12-11 storm: a finished park that claimed NO work
# item and carries NO pull request, its painpoint an ECHO of the lane
# backpressure (the drained-lane park route's own text). Before the
# retirement the painpoint forced a packet and the agent pass burned a
# full firing writing a mechanical refused verdict per shape. Now the
# shape skips before any packet or mark — LLM-free, permanently.
let zero_work_state = (mktemp -t adjudicator-zero-work.XXXXXX.json)
write-shim-state $zero_work_state {
    items: [], claims: [], nextKey: 9300, log: [],
    runs: [
        {runId: "01ZEROWORKPARK00000000000", workflowSlug: "develop", status: "blocked", blockedReason: "parked", title: "the backpressure park", pullRequest: null, claimedItem: null, project: null}
        {runId: "01ZEROWORKFAIL00000000000", workflowSlug: "develop", status: "failed", title: "the engine-failure lap", pullRequest: null, claimedItem: null, project: null}
        # The CONTROL: the same shape carrying the routed lane-drained
        # marker still packets — the tranche-demand filing is a
        # worklist concern, never a zero-work verdict (work#2171 keeps
        # the ADR-0044 exception).
        {runId: "01LANEDRAINED000000000000", workflowSlug: "develop", status: "succeeded", title: "the drained-lane pass", pullRequest: null, claimedItem: null, project: null}
    ],
    marks: [],
    observations: [
        {runId: "01ZEROWORKPARK00000000000", seq: 1, category: "painpoint", text: "Lane backpressure recurrence: fabro_work_next(develop) answered blocked — the lane is drained behind the pending merge; park this lap and wait for the merge verdict"}
        {runId: "01LANEDRAINED000000000000", seq: 1, category: "note", text: "fact=lane-drained lane=develop\nthe develop lane holds no open item; no claim attempted"}
    ],
    radius: {}
}
let zero_work = (drive-envelope ($SCRIPTS_DIR | path join "fast-path.nu") $zero_work_state [] $ADJUDICATOR_RUN)
if $zero_work.exit_code != 0 {
    fail $"the zero-work sweep must exit 0: ($zero_work.stderr | str substring 0..300)"
}
let zw_record = ($zero_work.envelope | get -o context_updates | default {} | get -o "output.adjudication" | default null)
if $zw_record == null {
    fail "the zero-work lap must carry output.adjudication"
}
if ($zw_record | get -o skipped_zero_work | default []) != ["01ZEROWORKPARK00000000000", "01ZEROWORKFAIL00000000000"] {
    fail $"both zero-work shapes skip — the backpressure park and the item-less failure alike: ($zw_record | to json -r)"
}
if ($zw_record | get -o packets | default [] | get -o run_id | default []) != ["01LANEDRAINED000000000000"] {
    fail $"the routed lane-drained marker still packets \(the one worklist filing, ADR-0044's exception\): ($zw_record | to json -r)"
}
let zw_marks = (open --raw $zero_work_state | from json | get -o marks | default [])
if ($zw_marks | is-not-empty) {
    fail $"the zero-work lap marks nothing: ($zw_marks | to json -r)"
}
rm -f $zero_work_state

# --- work#2171: the verdict door's settled answer (work#2172, in
# review) is the benign settled-skip in the fast path too. The shim's
# markFail harness refuses the trivial enabled mark with the typed
# `verdict_settled` code; the sweep must NOT fail, NOT retry, and NOT
# packet the run — the door's answer is the authority.
let door_state = (mktemp -t adjudicator-door-settled.XXXXXX.json)
write-shim-state $door_state {
    items: [], claims: [], nextKey: 9301, log: [],
    runs: [
        {runId: "01DOORSETTLED000000000000", workflowSlug: "develop", status: "succeeded", title: "the already-settled run", pullRequest: {owner: "denkhaus", repo: "fabro", number: 801}, claimedItem: "denkhaus/work#1", project: "fabro"}
    ],
    marks: [],
    observations: [],
    radius: {},
    markFail: {"01DOORSETTLED000000000000": "verdict_settled"},
}
let door_lap = (drive ($SCRIPTS_DIR | path join "fast-path.nu") $door_state [] $ADJUDICATOR_RUN)
if $door_lap.exit_code != 0 {
    fail $"the verdict door's settled answer must never fail the sweep \(work#2171\): ($door_lap.stderr | str substring 0..300)"
}
if not ($door_lap.stdout | str contains "already settled") {
    fail $"the settled-skip names the door's answer: ($door_lap.stdout | str substring 0..300)"
}
let door_state_after = (open --raw $door_state | from json)
if (($door_state_after | get -o marks | default []) | is-not-empty) {
    fail "a settled-refused mark records no verdict — the door refused the write"
}
rm -f $door_state

# --- Negative arm: a missing FABRO_SERVER is refused loudly.
refuses-missing-server ($SCRIPTS_DIR | path join "fast-path.nu") $state

# --- Hard-transport arm (#1132): a CLI that answers non-zero fails the
# stage — the read-queue-hard wrapper's shared policy for all three
# pass scripts. /bin/false stands in for a dying binary; the sweep must
# exit 1 naming the queue read, never swallow the failure.
let dead_bin = (do {
    with-env {FABRO_BIN: "/bin/false", FABRO_SERVER: "http://127.0.0.1:1"} {
        nu ($SCRIPTS_DIR | path join "fast-path.nu")
    }
} | complete)
if $dead_bin.exit_code != 1 {
    fail $"a non-zero queue read must fail the stage: exit ($dead_bin.exit_code)"
}
if not ($dead_bin.stderr | str contains "run queue read failed") {
    fail $"the hard wrapper must name the failed read: ($dead_bin.stderr | str substring 0..160)"
}

# --- The real-parser argv pin (the closeout-smoke precedent): the shim
# is position-blind, so every outbound argv is pinned against the REAL
# binary on a dead server — a clap parse error ('unexpected argument')
# is distinguishable from the expected transport failure. The run
# facade's grammar is verb-first (the workflow positional would eat a
# leading subcommand after a flag).
do {
    let dead = "http://127.0.0.1:1"
    pin-argvs $dead [
        [run queue --field merge --workflow develop --json --server $dead]
        [run mark "01M5844J1FDD" merge=enabled --server $dead]
        [observation --server $dead list --run-id "01M5844J1FDD" --json]
        [observation --server $dead feed --run-id "01M5844J1FDD" --triage untriaged --sort recorded --limit 100 --page 1 --json]
        [observation --server $dead manage --run-id "01M5844J1FDD" --seq 3 --action no-filing --reason "the settle disposition (work#1953)" --json]
        [work --server $dead radius --project fabro "denkhaus/work#1" --json]
        [work --server $dead comments --project fabro "denkhaus/work#1" --json]
        [work --server $dead show --project fabro "denkhaus/work#1" --json]
    ]
}

# --- The work#1419 decision table (the merger smoke's label-arm
# precedent): the pure trigger pins the park class — the mandated
# `already landed:` prefix parks (whitespace- and case-tolerant), prose
# that merely mentions an already-landed fix never does, and the other
# note classes stay untouched. The fold adds the verbatim capture:
# already-landed-note-of returns the matched note's exact text (case
# and whitespace as recorded), null on every non-trigger — the text
# the park carries as its verdict rationale.
use ../../../scripts/lib/lap_transport.nu [has-already-landed-note, already-landed-note-of]
use fast-path.nu [cap-batch, batch-size]
def expect-park [notes: list<string>, want: bool]: nothing -> nothing {
    let observations = ($notes | enumerate | each {|pair|
        {seq: $pair.index, category: "note", text: $pair.item}
    })
    let got = (has-already-landed-note $observations)
    if $got != $want {
        print -e $"smoke: FAIL — has-already-landed-note ($notes | to json -r) gave ($got), wanted ($want)"
        exit 1
    }
}
expect-park ["already landed: denkhaus/work#4 — fix in 6d7cf0f0b; per criterion: c1 PASS (worktree); residual: none"] true
expect-park ["  ALREADY LANDED: denkhaus/work#5 — fix in 15e3525f9; residual: the follow-up stays open"] true
expect-park ["the analyst suspected the fix had already landed, but the claim predates it"] false
expect-park ["stale basis: denkhaus/work#4 — the body's paths moved"] false
expect-park ["parked-fork: should the residual file as unfinished or exempt?"] false
expect-park ["fact=lane-drained lane=develop\nthe develop lane holds no open item"] false
expect-park ["nothing durable to record"] false
expect-park [] false
def expect-note [notes: list<string>, want: any]: nothing -> nothing {
    let observations = ($notes | enumerate | each {|pair|
        {seq: $pair.index, category: "note", text: $pair.item}
    })
    let got = (already-landed-note-of $observations)
    if $got != $want {
        print -e $"smoke: FAIL — already-landed-note-of ($notes | to json -r) gave ($got), wanted ($want)"
        exit 1
    }
}
expect-note [$LANDED_NOTE_A] $LANDED_NOTE_A
expect-note ["  " + $LANDED_NOTE_B] $LANDED_NOTE_B
expect-note [$LANDED_NOTE_A, $LANDED_NOTE_B] $LANDED_NOTE_A
expect-note ["the analyst suspected the fix had already landed, but the claim predates it"] null
expect-note [] null
# --- The batch (work#1778): one lap takes at most x.batch_size packets,
# the queue keeps the rest. Pinned on the pure cut, then on the declared
# attribute, then on the driven envelope.
def expect-batch [want_len: int, want_remaining: int, want_first: int, packets: list<any>, batch: int, what: string]: nothing -> nothing {
    let cut = (cap-batch $packets $batch)
    if (($cut.packets | length) != $want_len) or ($cut.remaining != $want_remaining) or ($cut.packets.0 != $want_first) {
        print -e $"smoke: FAIL — cap-batch ($what) gave \(($cut.packets | length)) packets, remaining \(($cut.remaining)), first \(($cut.packets.0)); wanted ($want_len), ($want_remaining), ($want_first)"
        exit 1
    }
}
let thirty = (0..29 | each {|i| $i })
expect-batch 25 5 0 $thirty 25 "30 packets, batch 25: cut to the first 25"
expect-batch 4 0 0 [0 1 2 3] 25 "4 packets, batch 25: untouched"
expect-batch 25 0 0 (0..24 | each {|i| $i }) 25 "exactly the batch: untouched"
if ($adjudication.remaining_in_queue) != 0 or ($adjudication.batch_size) != 25 {
    print -e $"smoke: FAIL — the driven envelope carries batch_size \(($adjudication.batch_size)) and remaining_in_queue \(($adjudication.remaining_in_queue)); wanted 25 and 0 for the four-packet fixture"
    exit 1
}
let graph_ok = (mktemp -t adjudicator-batch.XXXXXX.fabro)
"x.batch_size=25," | save --force $graph_ok
if (batch-size $graph_ok) != 25 {
    print -e "smoke: FAIL — batch-size did not read x.batch_size from the graph"
    exit 1
}
let graph_none = (mktemp -t adjudicator-batch.XXXXXX.fabro)
"max_visits=30," | save --force $graph_none
let refused = (try { batch-size $graph_none; 'accepted' } catch { 'refused' })
if $refused != 'refused' {
    print -e "smoke: FAIL — batch-size accepted a graph without x.batch_size"
    exit 1
}
rm -f $graph_ok $graph_none

rm -f $state $empty_state
end-fail-gate
print "adjudicator-fast-path-smoke: ok — trivial marks split by pull request, packets for painpoint/radius/parked runs, the parked re-entry gate (fresh item movement re-enters, stale waits, work#1523), already-landed parks with the claim pinned and the note verbatim (work#1419 fold), blocked finished parks reach the sweep, park with their note and re-enter ungated (work#2155), verification-only parks park on the criteria-met note with the claim pinned, re-enter ungated and ride the verified chain while evidence-less forks stay gated (work#2163), the zero-work shapes skip LLM-free and the lane-drained filing still packets (work#2171), the verdict door's settled answer is the benign settled-skip (work#2171), the settle chain lands: agent verdict merge=verified, item closes, park resolves, no third lap (work#2165), fact-head dedupe, filter, routing envelope"

# Sourcing fast-path.nu imports its `def main`; nu auto-invokes it after
# the top level runs — exit explicitly so the smoke never reaches it.
exit 0
