#!/usr/bin/env nu
# The lap-transport module (denkhaus/work#2126, arch review STRONG
# 2026-12-10 STRONG 2/3): stage-to-stage records as DATA, not prose
# parsing. Before this module the cross-lap grammar was spread over
# four scripts plus prompts — `verdict:` (work_channel mark-run-hard),
# `parked-fork:` / `park-resolved:` (settle.nu's own consts), the
# `fact=packets-emitted runs=` prefix (reconcile.nu's parser), the
# planner-mandated `already landed:` prefix (fast-path.nu), the routed
# fact registry (fast-path.nu's ROUTED_NOTE_HEADS), and the ULID
# extraction regexed out of prose (settle.nu's first-ulid). Each new
# arm was a head constant in one script, a parser walk in another, and
# a sentence in a prompt.
#
# This module is the ONE home of that grammar:
#   - HEADS: the registry of note heads (the enum) — a new head joins
#     HERE, once, and every reader sees it. work#2176 adds the
#     recommendation-mode heads: `recommend:` (the agent's proposal
#     evidence, never settling) and `dispose-refused:` (the dispose
#     stage's operator disposition, settling for the lap).
#   - ROUTED_NOTE_FACTS: the routed note classes (work#1146) — a new
#     class joins HERE plus the recording stage's `fact=<name>` head,
#     never in a consumer's local list.
#   - writers: pure renderers producing the {category, text} record a
#     caller hands to its ONE observation-record executor line
#     (ADR-0015: one line one executor — the door write stays at the
#     call site, byte-identical to the shapes the prompts produce).
#   - readers: the reader library — settled-runs (the settle filter),
#     packets (the reconcile worklist), resolutions (the resolve-arm
#     dedupe), already-landed (the work#1419 park trigger), routed
#     (the deterministic escalation set). The triager and merger can
#     import the same readers.
#
# WIRE FORMAT (unchanged, deliberately): the heads stay byte-compatible
# with what the PROMPTS already record (the adjudicate prompt's
# `verdict: <run> <field>=<value> because ...` and `parked-fork:`
# notes, the develop planner's `already landed:` note) — the prompts
# are writers ADR-0015 keeps outside this module's executors, so the
# grammar this module owns is the one they already speak. The
# engine's stdin envelope (context.output.*) stays the intra-run
# channel; this module covers the cross-lap/persisted observation
# surface (ADR-0038: observations are platform records — the storage
# stands, only the grammar ownership moved).
#
# Round-trip pin: .fabro/scripts/lap-transport-fixtures.nu drives every
# writer into every reader without a live door (the pure battery the
# item's Closes-when demands).

use fact_head.nu [parse-head]

# ULID-shaped token: 26 chars, Crockford base32 (no I/L/O/U).
const ULID_RE = '^[0-9A-HJKMNP-TV-Z]{26}$'

# The lap note head registry — the ONE place a stage-to-stage record's
# head lives (work#2126). Each entry names the head exactly as the
# recording side (script writer or prompt duty) emits it.
const HEADS = {
    # A verdict a lap settled for a run: `verdict: <run> <field>=<value> — <why>`
    # (mark-run-hard's rationale channel, work#1409's cleanup surface).
    verdict: 'verdict:'
    # A question that parked a run (the adjudicate prompt's duty):
    # `parked-fork: <run> <question ...>`
    parked_fork: 'parked-fork:'
    # A park THIS lap resolved through the run-resolve door (work#2081):
    # `park-resolved: <run> — <why>`
    park_resolved: 'park-resolved:'
    # The packet worklist the fast path emitted for the agent pass
    # (work#1615): `fact=packets-emitted runs=<comma ids>`
    packets_emitted: 'fact=packets-emitted runs='
    # The planner's already-landed evidence note (work#1419), a
    # prompt-mandated prefix: `already landed: <item key> — ...`
    already_landed: 'already landed:'
    # The planner's verification-only evidence note (work#1994, the
    # two-branch-rule branch (b)), a prompt-mandated prefix — the
    # criteria-met-no-fix-commit token below: the item's acceptance
    # criteria are met by PRE-EXISTING tree state and no referencing
    # commit exists. The parked-run trigger beside the already-landed
    # head (work#2163: the fast path refused these parks — the note
    # prefix is the one deterministic surface they carry).
    verification_only: 'criteria met, no fix commit:'
    # The adjudicate pass's recommendation note (work#2176, ADR-0061
    # decision 5): `recommend: <run> <field>=<value> because ...` — the
    # agent's evidence record for the proposal it handed the dispose
    # stage. NOT a settling head: a proposal alone never settles, the
    # dispose stage's mark does.
    recommend: 'recommend:'
    # The dispose stage's operator disposition (work#2176): a proposal
    # that failed its structural/consistency validation —
    # `dispose-refused: <run> — <rule>: <detail>`. NO mark rode it; the
    # packet routes to the operator disposition through the established
    # onward edges, and the reason note drops the packet for THIS lap
    # (the settle filter's qualifying set below).
    dispose_refused: 'dispose-refused:'
    # The adjudicate pass's in-lap landed-evidence note (work#2213):
    # `landed-evidence: <item key> <commit/PR, per-criterion outcomes>`
    # — the tree check's own record when the packet carries NO planner
    # note. NOT a settling head: the dispose stage's verified rule
    # reads it as the SECOND evidence source beside `already landed:`,
    # the work#2165 protection intact (evidence sits in recorded
    # observations, never in assertion).
    landed_evidence: 'landed-evidence:'
    # The adjudicate pass's blob-diff review evidence note (the
    # PR-less blob-only class): `fact=blob-review-evidence <item key> —
    # per criterion: ...` — the agent pulled the run's FULL patch
    # through the checkpoint blob pages and reviewed it per criterion.
    # The landed-evidence spelling for a patch that exists ONLY as
    # checkpoint blobs (no commit, no pull request to cite). NOT a
    # settling head: the dispose stage's verified rule reads it beside
    # `landed-evidence:`, the work#2165 protection intact.
    blob_review_evidence: 'fact=blob-review-evidence'
}

# The note heads that drop a packet in the settle filter (work#1906,
# work#2176): every verdict the dispose stage wrote or the sweep
# settled (`verdict:`), every park question (`parked-fork:`), and every
# dispose refusal (a proposal that failed validation — the operator
# disposition; the packet never re-serves THIS lap, the run re-enters
# as a packet next lap where the failure note rides its context).
const SETTLING_HEADS = [$HEADS.verdict $HEADS.parked_fork $HEADS.dispose_refused]

# The routed note classes (work#1146): note FACT names (the machine
# head's `fact=` token) that deterministically escalate a run to the
# agent pass. The recording side is the develop start stage's
# lane-drained marker (work#1144); new classes join HERE and as a
# `fact=<name>` head in the recording stage, never in a consumer's
# local list.
const ROUTED_NOTE_FACTS = ['lane-drained']

# --- writers: pure renderers (ADR-0015 — the door write stays at the
# caller's ONE executor line; these return the {category, text}
# record to hand it). Plain-string concatenation: the notes carry run
# ids, item keys, and prose tails — never an interpolated string over
# unreviewed text (the battery-runner interpolation footguns).

# Render a settled-verdict note: `verdict: <run> <field>=<value> — <why>`.
export def verdict-note [
    run_id: string,
    field: string,
    verdict: string,
    why: string
]: nothing -> record<category: string, text: string> {
    {category: 'note', text: ($HEADS.verdict + ' ' + $run_id + ' ' + $field + '=' + $verdict + ' — ' + $why)}
}

# Render a park-resolution note (work#2081): `park-resolved: <run> — <why>`.
export def resolved-note [
    run_id: string,
    why: string
]: nothing -> record<category: string, text: string> {
    {category: 'note', text: ($HEADS.park_resolved + ' ' + $run_id + ' — ' + $why)}
}

# Render the dispose stage's operator-disposition note (work#2176):
# `dispose-refused: <run> — <rule>: <detail> (proposed <verdict>)` — the
# validation failure recorded as the reason, NO mark riding it.
export def dispose-refused-note [
    run_id: string,
    rule: string,
    detail: string,
    verdict: string
]: nothing -> record<category: string, text: string> {
    {category: 'note', text: ($HEADS.dispose_refused + ' ' + $run_id + ' — ' + $rule + ': ' + $detail + ' (proposed ' + $verdict + ')')}
}

# Render the packet worklist note (work#1615): the run ids the agent
# pass was asked to settle, comma-joined — the reconcile stage's
# worklist contract.
export def packets-note [run_ids: list<string>]: nothing -> record<category: string, text: string> {
    {category: 'note', text: ($HEADS.packets_emitted + ($run_ids | str join ','))}
}

# Render the reconcile stage's truth note (work#1615): the
# machine-classified disposition of every packet, empty classes as `-`
# (grep-stable). The paren interpolations are intentional
# subexpressions (the pattern reconcile.nu ran since work#1615).
export def reconcile-truth-note [
    total: int,
    enabled: list<string>,
    parked: list<string>,
    verified: list<string>,
    refused: list<string>,
    holes: list<string>
]: nothing -> record<category: string, text: string> {
    let spell = {|ids| if ($ids | is-empty) { '-' } else { $ids | str join ',' } }
    {
        category: 'note',
        text: $"($HEADS.verdict) reconcile ($total) packets — enabled (do $spell $enabled); parked (do $spell $parked); verified (do $spell $verified); refused (do $spell $refused); holes (do $spell $holes)"
    }
}

# --- readers: the reader library (work#2126's Direction). The ULID
# extraction and prefix matching are module internals — no consumer
# regexes prose again.

# The note text's first ULID-shaped token: a run id embedded in a note
# head line. Null when the note carries none.
def first-ulid [text: string]: nothing -> any {
    let ids = ($text | split row -r '[^0-9A-HJKMNP-TV-Z]' | where {|t| ($t =~ $ULID_RE)})
    if ($ids | is-empty) { null } else { $ids.0 }
}

# The run ids the lap's own notes settled (work#1906): qualifying note
# heads only, the first ULID token each, deduplicated. Every other
# note settles nothing (fail-open per note: the reconcile stage stays
# the truth record).
export def settled-runs [observations: list<any>]: nothing -> list<string> {
    $observations
    | where {|o| ($o.category? == 'note')}
    | each {|o| ($o.text | str trim)}
    | where {|t| ($SETTLING_HEADS | any {|head| ($t | str starts-with $head)})}
    | each {|t| (first-ulid $t)}
    | where {|id| $id != null}
    | uniq
}

# The run ids this lap's notes already resolved through the
# run-resolve door (work#2081): the resolve arm's lap dedupe — the same
# walk `settled-runs` reads, its own head.
export def resolutions [observations: list<any>]: nothing -> list<string> {
    $observations
    | where {|o| ($o.category? == 'note')}
    | each {|o| ($o.text | str trim)}
    | where {|t| ($t | str starts-with $HEADS.park_resolved)}
    | each {|t| (first-ulid $t)}
    | where {|id| $id != null}
    | uniq
}

# The run ids the lap's notes parked with a fork question (work#2176):
# the `parked-fork:` head only — the dispose stage's parked rule reads
# it (a parked proposal needs its operator question on the lap before
# the park writes).
export def parked-fork-runs [observations: list<any>]: nothing -> list<string> {
    $observations
    | where {|o| ($o.category? == 'note')}
    | each {|o| ($o.text | str trim)}
    | where {|t| ($t | str starts-with $HEADS.parked_fork)}
    | each {|t| (first-ulid $t)}
    | where {|id| $id != null}
    | uniq
}

# Whether a token is ULID-shaped (26 chars, Crockford base32 — no
# I/L/O/U): the note-embedded run id grammar. work#2176 exports it for
# the dispose stage's recommendation-present rule — the grammar lives
# here, never a private regex copy.
export def is-ulid [token: string]: nothing -> bool {
    ($token =~ $ULID_RE)
}

# The packet run ids off the lap's OWN observations (work#1615): the
# LAST `fact=packets-emitted runs=<ids>` note (the fast path's retries
# could record more than one; the last is the freshest sweep),
# comma-separated, deduplicated, whitespace-trimmed. Null when the
# note never landed — the fast path's contract breach, a fact failure
# the caller owns.
export def packets [observations: list<any>]: nothing -> any {
    let notes = ($observations
        | where {|o| ($o.category? == 'note')}
        | each {|o| ($o.text | str trim)}
        | where {|t| ($t | str starts-with $HEADS.packets_emitted)})
    if ($notes | is-empty) { return null }
    let raw = ($notes | last | str replace ($HEADS.packets_emitted) '')
    $raw | split row ',' | str trim | where {|id| not ($id | is-empty)} | uniq
}

# The FIRST of the run's observations carrying the planner's
# ALREADY-LANDED evidence note (work#1419) — its text VERBATIM (the
# mandated prefix `already landed: <item key> — fix in <sha>; per
# criterion: ...; residual: ...`, the develop planner prompt; the
# matched text is returned untouched, case and whitespace as
# recorded), null when no note matches. The prefix is the
# deterministic trigger — prose that merely mentions an already-landed
# fix never parks, and the park wins over painpoints or an open radius
# (the note IS the verdict; the worktree verification already
# happened). The verbatim text is what the park carries as its
# verdict rationale (the mark-run note, work#1419 fold).
export def already-landed-note-of [observations: list<any>]: nothing -> any {
    let matches = ($observations
        | where {|o| ($o.category? == 'note')}
        | where {|o| ($o.text | str trim | str lowercase | str starts-with ($HEADS.already_landed | str lowercase))})
    if ($matches | is-empty) { null } else { $matches | first | get text }
}

# Pure: whether the observations carry the planner's ALREADY-LANDED
# evidence note (work#1419) — the parked trigger beside
# already-landed-note-of's verbatim capture.
export def has-already-landed-note [observations: list<any>]: nothing -> bool {
    (already-landed-note-of $observations) != null
}

# The FIRST of the run's observations carrying the planner's
# VERIFICATION-ONLY evidence note (work#1994, the two-branch-rule
# branch (b)) — its text VERBATIM (the mandated prefix `criteria met,
# no fix commit: <item key>; per criterion: <criterion>: PASS (<how
# verified>), ...; residual: ...`, the develop planner prompt; the
# matched text is returned untouched, case and whitespace as
# recorded), null when no note matches. The prefix is the
# deterministic trigger — prose that merely mentions the shape never
# triggers (the work#1419 prefix discipline). This note is the parked
# run's evidence surface (work#2163): its per-criterion PASS records
# are what the blocked review verifies against the tree.
export def verification-only-note-of [observations: list<any>]: nothing -> any {
    let matches = ($observations
        | where {|o| ($o.category? == 'note')}
        | where {|o| ($o.text | str trim | str lowercase | str starts-with ($HEADS.verification_only | str lowercase))})
    if ($matches | is-empty) { null } else { $matches | first | get text }
}

# Pure: whether the observations carry the planner's VERIFICATION-ONLY
# evidence note — the parked trigger beside
# verification-only-note-of's verbatim capture.
export def has-verification-only-note [observations: list<any>]: nothing -> bool {
    (verification-only-note-of $observations) != null
}

# Pure (work#2213): whether the LAP's own observations carry a
# landed-evidence note for the ITEM — the item key is the join. Two
# spellings qualify: the `landed-evidence:` head the adjudicate prompt
# mandates when the packet has no planner note and the tree check ran,
# and the `fact=blob-review-evidence` head for a patch that exists ONLY
# as checkpoint blobs (no commit, no pull request — the agent pulled
# the full patch through the blob pages and reviewed it per criterion).
# Evidence for another item never verifies this packet, and prose that
# merely mentions the item under another head never matches.
export def has-in-lap-landed-evidence [observations: list<any>, item_key: string]: nothing -> bool {
    if ($item_key | is-empty) { return false }
    let heads = [$HEADS.landed_evidence $HEADS.blob_review_evidence]
    not (($observations
        | where {|o| ($o.category? == 'note')}
        | where {|o|
            let lowered = ($o.text | str trim | str lowercase)
            ($heads | any {|head| ($lowered | str starts-with ($head | str lowercase))})
        }
        | where {|o| ($o.text | str contains $item_key)}
        | is-empty))
}

# The note texts whose machine head names a routed fact (work#1146) —
# the deterministic escalation surface beside the painpoints. New
# classes register in ROUTED_NOTE_FACTS above, never here.
export def routed-notes [observations: list<any>]: nothing -> list<string> {
    $observations
    | where {|o| ($o.category? == 'note')}
    | where {|o|
        let head = (parse-head $o.text)
        $head != null and ($head | get -o fact | default '') in $ROUTED_NOTE_FACTS
    }
    | get text
}
