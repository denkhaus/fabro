#!/usr/bin/env nu
# Lap-transport round-trip battery (denkhaus/work#2126): pins the
# module's writer-to-reader round-trips WITHOUT live doors — the pure
# battery the item's Closes-when demands. Every arm renders a record
# through a module writer and reads it back through a module reader
# (or feeds a legacy PROMPT-shaped note through a reader, since the
# prompts are writers ADR-0015 keeps outside the module's executors):
#
#   1. verdict-note   -> settled-runs       (the mark-run-hard rationale
#                                            channel, work#1409)
#   2. the prompt's legacy `verdict:`/`parked-fork:` prose heads parse
#      unchanged (byte-compat: the adjudicate prompt is a writer this
#      module must keep reading)
#   3. packets-note   -> packets            (the work#1615 worklist
#                                            contract: fast path writes,
#                                            reconcile reads)
#   4. resolved-note  -> resolutions        (the work#2081 resolve-arm
#                                            dedupe)
#   5. reconcile-truth-note renders the work#1615 truth line
#      grep-stably (empty classes as `-`)
#   6. already-landed: case/whitespace-tolerant trigger, verbatim
#      capture, mention-only never matches (work#1419)
#   7. routed notes: `fact=lane-drained` escalates, unregistered facts
#      and headless prose never do (work#1146)
#   7b. the work#2176 heads: dispose-refused-note -> settled-runs (the
#       operator disposition drops its packet for the lap), the
#       recommendation note never settles, parked-fork-runs isolates
#       the park questions, is-ulid answers rule 1
#   8. the one-home property: the head registry lives in the module and
#      NO consumer script carries its own copy — the repo-shape arm
#      (release-sha-fixtures' pattern) pinning that a new routed class
#      or settle head touches exactly ONE file plus its smoke.
#
# Boundary cases ride along: stray-mention notes settle nothing, a
# no-ULID note settles nothing, the LAST packets note wins, and the
# dedupe holds across repeated notes.
#
#   nu .fabro/scripts/lap-transport-fixtures.nu

const DIR = (path self | path dirname)
use lib/lap_transport.nu [
    verdict-note, resolved-note, packets-note, reconcile-truth-note,
    settled-runs, packets, resolutions,
    already-landed-note-of, has-already-landed-note, routed-notes,
    has-in-lap-landed-evidence,
    dispose-refused-note, parked-fork-runs, is-ulid
]

def fail [what: string]: nothing -> nothing {
    print -e $"lap-transport-fixtures: FAIL — ($what)"
    exit 1
}

def expect [got, want, what: string] {
    if ($got != $want) { fail $"($what): got ($got | to json -r), want ($want | to json -r)" }
    print $"ok — ($what)"
}

# ULID-shaped fixture ids (26 chars, Crockford base32 — no I/L/O/U).
const RUN_A = "01PCKTRNAAAA00000000000001"
const RUN_B = "01PCKTRNBBBB00000000000002"
const RUN_C = "01PCKTRNCCCC00000000000003"
const RUN_D = "01PCKTRNDDDD00000000000005"

def obs [text: string, category: string = 'note']: nothing -> record {
    {seq: 0, category: $category, text: $text}
}

# --- 1. verdict-note -> settled-runs (the mark-run-hard channel).
let verdict_rec = (verdict-note $RUN_A 'merge' 'refused' 'the claimed item closed; the records ride the triager')
expect $verdict_rec {category: 'note', text: $"verdict: ($RUN_A) merge=refused — the claimed item closed; the records ride the triager"} "verdict-note renders the work#1409 rationale bytes"
expect (settled-runs [(obs $verdict_rec.text)]) [$RUN_A] "the module's own verdict note round-trips through settled-runs"

# --- 2. the prompt's legacy prose heads parse unchanged (the
# adjudicate prompt writes `because ...` tails and `parked-fork:`
# questions — the module must read the grammar the prompts speak).
expect (settled-runs [
    (obs $"verdict: ($RUN_B) merge=enabled because the facts support the claim")
    (obs $"parked-fork: ($RUN_C) the scope call is the operator's: republish or archive?")
    (obs $"note: the stray run ($RUN_D) was mentioned in passing")
    (obs $"fact=lane-drained lane=develop\nthe develop lane holds no open item")
]) [$RUN_B $RUN_C] "legacy prompt heads settle; mentions and other heads settle nothing"
expect (settled-runs [(obs 'verdict: no run id embedded here — prose only')]) [] "a settling head without a ULID settles nothing"
expect (settled-runs [
    (obs $"verdict: ($RUN_A) merge=refused — first")
    (obs $"parked-fork: ($RUN_A) second shape, same run")
]) [$RUN_A] "repeated settlements of the same run dedupe"
expect (settled-runs [(obs 'plain prose' 'painpoint')]) [] "only note-category records settle"

# --- 3. packets-note -> packets (the work#1615 worklist contract).
let packets_rec = (packets-note [$RUN_A $RUN_B $RUN_C])
expect $packets_rec {category: 'note', text: $"fact=packets-emitted runs=($RUN_A),($RUN_B),($RUN_C)"} "packets-note renders the worklist bytes"
expect (packets [(obs $packets_rec.text)]) [$RUN_A $RUN_B $RUN_C] "the module's own packets note round-trips through packets"
expect (packets [
    (obs $"fact=packets-emitted runs=($RUN_A),($RUN_B)")
    (obs $"fact=packets-emitted runs=($RUN_C)")
]) [$RUN_C] "the LAST packets note is the freshest sweep (work#1615 retries)"
expect (packets [(obs 'no worklist note this lap')]) null "a missing worklist note is null — the caller's fact failure"
expect (packets [(obs $"fact=packets-emitted runs=($RUN_A), ($RUN_A) ,($RUN_B)")]) [$RUN_A $RUN_B] "worklist ids trim and dedupe"
expect (packets []) null "no observations is a missing note, not an empty worklist"

# --- 4. resolved-note -> resolutions (the work#2081 dedupe).
let resolved_rec = (resolved-note $RUN_D 'the claimed item closed; the park settled to its recorded terminal verdict (work#2081)')
expect $resolved_rec {category: 'note', text: ('park-resolved: ' + $RUN_D + ' — the claimed item closed; the park settled to its recorded terminal verdict (work#2081)')} "resolved-note renders the work#2081 bytes"
expect (resolutions [(obs $resolved_rec.text)]) [$RUN_D] "the module's own resolution note round-trips through resolutions"
expect (resolutions [
    (obs $"park-resolved: ($RUN_A) — one")
    (obs $"verdict: ($RUN_B) merge=refused — not a resolution")
]) [$RUN_A] "resolutions read their own head only; verdict notes never resolve"
expect (resolutions [(obs 'park-resolved: an operator note without a run id')]) [] "a resolution head without a ULID resolves nothing"

# --- 5. the reconcile truth note renders grep-stably (work#1615).
# The class parens are nu interpolation syntax, never literal bytes —
# the original reconcile.nu rendered the same shape (probed
# byte-for-byte before the port): `enabled <ids>; parked -; ...`.
let truth_rec = (reconcile-truth-note 4 [$RUN_A] [$RUN_B] [] [$RUN_C] [$RUN_D])
expect $truth_rec.text $"verdict: reconcile 4 packets — enabled ($RUN_A); parked ($RUN_B); verified -; refused ($RUN_C); holes ($RUN_D)" "reconcile-truth-note renders empty classes as the grep-stable dash"

# --- 6. the already-landed trigger (work#1419): prefix match is
# whitespace- and case-tolerant, the capture is verbatim.
const LANDED_A = "already landed: denkhaus/work#4 — fix in 6d7cf0f0b; per criterion: c1 PASS (worktree); residual: none"
expect (already-landed-note-of [(obs $LANDED_A)]) $LANDED_A "the already-landed note is captured verbatim"
expect (already-landed-note-of [(obs ('  ALREADY LANDED: denkhaus/work#5 — fix in 15e3525f9; residual: the follow-up stays open'))]) '  ALREADY LANDED: denkhaus/work#5 — fix in 15e3525f9; residual: the follow-up stays open' "the prefix match is case- and whitespace-tolerant, the capture verbatim (spaces kept)"
expect (has-already-landed-note [(obs 'the analyst suspected the fix had already landed, but the claim predates it')]) false "a mere mention of already-landed never triggers"
expect (already-landed-note-of [(obs $"parked-fork: ($RUN_B) should the residual file as unfinished or exempt?")]) null "other note heads are never already-landed"

# --- 6b. the in-lap landed-evidence reader (work#2213): the head
# prefix match is whitespace- and case-tolerant, the ITEM KEY is the
# join, and prose under another head never matches.
expect (has-in-lap-landed-evidence [(obs 'landed-evidence: denkhaus/work#4 — fix in 6d7cf0f0b via PR #936; per criterion: c1 PASS (worktree); residual: none')] 'denkhaus/work#4') true "the in-lap evidence note matches its item"
expect (has-in-lap-landed-evidence [(obs '  LANDED-EVIDENCE: denkhaus/work#5 — fix in 15e3525f9; residual: none')] 'denkhaus/work#5') true "the head match is case- and whitespace-tolerant"
expect (has-in-lap-landed-evidence [(obs 'landed-evidence: denkhaus/work#9 — fix in 6d7cf0f0b; residual: none')] 'denkhaus/work#4') false "evidence for another item never verifies this packet"
expect (has-in-lap-landed-evidence [(obs 'the tree check confirmed the fix for denkhaus/work#4')] 'denkhaus/work#4') false "prose without the head never matches"
expect (has-in-lap-landed-evidence [(obs 'landed-evidence: denkhaus/work#4 — fix in 6d7cf0f0b')] '') false "an empty item reference matches nothing"

# --- 6c. the blob-review-evidence spelling (the PR-less blob-only
# class): the `fact=blob-review-evidence` head is a landed-evidence
# spelling — same item-key join, same case/whitespace tolerance, prose
# under another head never matches, and the note never settles (the
# dispose mark does).
expect (has-in-lap-landed-evidence [(obs 'fact=blob-review-evidence denkhaus/work#6 — patch pulled through the checkpoint blob pages; per criterion: c1 PASS (blob); residual: none')] 'denkhaus/work#6') true "the blob-review-evidence note matches its item"
expect (has-in-lap-landed-evidence [(obs '  FACT=BLOB-REVIEW-EVIDENCE denkhaus/work#7 — per criterion: c1 PASS')] 'denkhaus/work#7') true "the blob head match is case- and whitespace-tolerant"
expect (has-in-lap-landed-evidence [(obs 'fact=blob-review-evidence denkhaus/work#9 — per criterion: c1 PASS')] 'denkhaus/work#4') false "blob evidence for another item never verifies this packet"
expect (has-in-lap-landed-evidence [(obs 'the agent reviewed the blob pages for denkhaus/work#4')] 'denkhaus/work#4') false "prose without a landed head never matches"
expect (settled-runs [(obs 'fact=blob-review-evidence denkhaus/work#4 — per criterion: c1 PASS')]) [] "the blob evidence note never settles — the dispose mark does"

# --- 7. routed notes (work#1146): the registry's classes escalate.
expect (routed-notes [
    (obs "fact=lane-drained lane=develop\nthe develop lane holds no open item")
    (obs "fact=some-unregistered-fact verdict=prose\nan unregistered class never escalates")
    (obs "prose with no head at all")
]) ["fact=lane-drained lane=develop\nthe develop lane holds no open item"] "a registered fact head escalates; unregistered facts and prose never"

# --- 7b. the work#2176 heads: the dispose stage's disposition note
# settles its packet for the lap, the recommendation note never
# settles, the parked-fork reader isolates the park questions, and the
# ULID grammar answers the recommendation-present rule.
let refused_rec = (dispose-refused-note $RUN_C 'criteria-cited' 'the proposal cites no criteria' 'enabled')
let refused_want = ('dispose-refused: ' + $RUN_C + ' — criteria-cited: the proposal cites no criteria (proposed enabled)')
expect $refused_rec {category: 'note', text: $refused_want} "dispose-refused-note renders the work#2176 disposition bytes"
expect (settled-runs [(obs $refused_rec.text)]) [$RUN_C] "the dispose refusal drops its packet for the lap (the settling set)"
expect (settled-runs [(obs $"recommend: ($RUN_D) merge=enabled because the criteria checked out")]) [] "the recommendation note never settles — the dispose mark does"
expect (parked-fork-runs [
    (obs $"parked-fork: ($RUN_A) the scope call is the operator's")
    (obs $"verdict: ($RUN_B) merge=refused — the item closed")
]) [$RUN_A] "parked-fork-runs isolates the park questions from the verdict notes"
expect (is-ulid $RUN_A) true "the ULID grammar accepts the Crockford alphabet"
expect (is-ulid "01BADILLOU000000000000000X") false "I, L, O and U are not in the grammar"
expect (is-ulid "too-short") false "a token that is not 26 chars never passes"

# --- 8. the one-home property (repo-shape arm): the head registry
# lives in the module — no consumer script carries its own copy. This
# is the pin behind the item's "a new routed class touches exactly one
# file plus its smoke" criterion: the grammar's home is singular.
let MODULE = ($DIR | path join 'lib' 'lap_transport.nu')
let module_text = (open --raw $MODULE)
for needle in ['verdict:' 'parked-fork:' 'park-resolved:' 'packets_emitted' 'already landed:' 'landed-evidence:' 'blob-review-evidence' 'lane-drained'] {
    if not ($module_text | str contains $needle) {
        fail $"the module must name the head \($needle\) — the registry's home"
    }
}
print "ok — the module names every registered head"

let consumers = [
    '.fabro/scripts/lib/work_channel.nu'
    '.fabro/workflows/adjudicator/scripts/settle.nu'
    '.fabro/workflows/adjudicator/scripts/reconcile.nu'
    '.fabro/workflows/adjudicator/scripts/fast-path.nu'
    '.fabro/workflows/adjudicator/scripts/dispose.nu'
]
# Consumers resolve relative to the repo root (the battery runs from
# the repo root per the battery-runner contract; path self names
# .fabro/scripts, so root = dirname dirname).
let ROOT = ($DIR | path dirname | path dirname)
for consumer in $consumers {
    let text = (open --raw ($ROOT | path join $consumer))
    if not ($text | str contains 'lap_transport.nu') {
        fail ('consumer ' + $consumer + ' must import the lap-transport module — no private grammar copies (work#2126)')
    }
    # Code shapes only: prose comments may still NAME a head while
    # documenting the channel (work_channel's rationale-channel note
    # documents `verdict:` without parsing it).
    for stale in ['SETTLING_HEADS' 'ROUTED_NOTE_HEADS' 'RESOLVED_HEAD' "starts-with 'fact=packets-emitted runs='" "'verdict: ' +"] {
        if ($text | str contains $stale) {
            fail ('consumer ' + $consumer + ' still carries the head constant/parser ' + $stale + ' — the grammar must live only in the module (work#2126)')
        }
    }
}
print "ok — every consumer imports the module and carries no private grammar copy"

print "lap-transport-fixtures: ok — every writer renders the reader's bytes, legacy prompt heads parse unchanged, and the grammar has exactly one home"
exit 0
