#!/usr/bin/env nu
# The adjudicator fast path (ADR-0039 stage D part 2, denkhaus/work#1107):
# the LLM-free batch sweep over the adjudication queue. One command stage
# walks the WHOLE worklist — every terminal develop run whose latest
# merge verdict is not settled — marks the trivial mass directly, and
# emits the non-trivial runs as packets for the agent pass (the
# evidence-to-reviewer pipe: scripts fetch, the agent judges).
#
# The trivial case (grilled 2026-11-02): no painpoints (after fact-head
# dedupe — engine retries re-record the first fact; the consumer
# collapses), no ROUTED note classes, and an empty closure radius.
# ROUTED NOTES supersede stage-C decision 5 (denkhaus/work#1146, user
# decision, sprint 81): a painpoint still forces the agent pass, AND a
# note whose machine head names a routed class escalates too — the
# marker registry below is the deterministic trigger surface.
# Unclassified notes never trigger anything, but they RIDE the packet
# context: the agent pass reads them whenever it runs. The trivial
# verdict splits by pull request: WITH one is merge: enabled; WITHOUT
# one (a failed or empty run) is merge: refused — the verdict means
# content-mergeable, and nothing to merge means refused.
#
# DEFERRED records (work#1775, superseding the 2026-10-30 two-category
# model): postponed follow-on work — a demand for the TRACKER, never a
# verdict input. They stay OUT of the forcing set (no trigger, unlike a
# painpoint or a routed note) and OUT of the packet context (the
# triager owns their disposition — ADR-0044's one-record-triage-owner;
# the routing predicates below key strictly on painpoint and note).
# Their soft-radius effect arrives through the server-side closure
# radius like a painpoint's, which is why only the radius COUNT can
# still escalate a deferred-bearing run.
#
# Parked runs re-enter every pass (only enabled and refused free a run):
# they route to the agent pass again — an open escalation is a judgment
# the fast path cannot resolve.
#
# BLOCKED PARKS (denkhaus/work#2155, operator directive 2026-12-11):
# the queue admits the finished parks — blocked runs on parked,
# soft_stop, or owner_pending, claim or no claim, deadlock park or
# backpressure park alike. The arms below decide per shape: an
# already-landed note parks with the note as the rationale and the
# claim HELD; next lap the park re-enters ungated (work#1968) and the
# blocked review settles it merge=verified, the item closing on the
# verdict. A park carrying a pull request never takes the LLM-free
# `enabled` (the merger's worklist keeps the terminal set): it packets.
#
# ZERO-WORK SHAPE (work#2171, ADR-0061 decision 5): a run that claimed
# NO work item and carries NO pull request delivered nothing — the
# lane-backpressure parks whose painpoints echoed the drained lane (the
# 2026-12-11 storm). Since work#2169 the fire-time pool read applies
# the grant guards, so the shape is unrepresentable on new flow; its
# arms RETIRED here: no packet (the LLM never judges a mechanical
# shape), no refused mark (the refusal released a claim that was never
# held and settled nothing but the queue read). The entry is skipped —
# the operator dispositions the backlog parks through the existing
# doors (ADR-0057: the gear is never the reaper). The routed-note
# classes are EXEMPT: the lane-drained marker is a worklist concern
# (the tranche-demand filing, ADR-0044's one exception), not a
# zero-work verdict input.
#
# HUMAN_NEEDED (work#1072, stage-F consequence): a run whose terminal
# kind is human_needed parks DIRECTLY, LLM-free — the deadlock exit
# itself means a human decision pends; the park needs no judgment. The
# decision request's own reason (lifecycle.error.message, the work#1418
# projection) rides the park verbatim when the queue entry carries one.
# The operator answers through the work-item comment channel; the next
# passes re-enter as parked and the agent pass verdicts once answered.
#
# ALREADY LANDED (work#1419, operator decision 2026-11-17): a run whose
# notes carry the planner's already-landed evidence note (the mandated
# `already landed:` prefix — item key, fix sha, per-criterion status,
# residual) parks DIRECTLY, LLM-free. The note IS the verdict: the fix
# sits in base history and the criteria verified in the worktree, so a
# judgment pass would re-prove nothing. The live exit routes through the
# develop graph's deadlock park (the run concludes human_needed and the
# arm above parks it); THIS arm is the net for the same class whose
# terminal kind never flipped — the backlog shape, a natural completion
# carrying the note. The MATCHED note rides the park VERBATIM as the
# verdict rationale (the mark-run note, the work#1419 code-review
# fold — a bare enum park reproduces "No reason was recorded." in a new
# costume). `parked` HOLDS the claim (the reconciler releases
# only a refused verdict), so the item waits pinned until the park
# settles; no skip either. The old shape refused these runs, releasing
# the claim every lap — the work#1300 burn this parks.
#
# The parked re-entry of this shape is UNGATED (work#1968, the
# operator's contract 2026-12-06): whether something really landed is
# an AGENT STEP. The already-landed park re-enters the agent pass as a
# packet every lap until the blocked review settles it — merge=verified
# (the claim holds through the close; the item closes on the verdict) —
# or the operator dispositions it. The other parked shapes stay under
# the work#1523 item-movement gate below.
#
# VERIFICATION-ONLY PARKS (work#2163, live specimens 2026-12-15: runs
# 01M9VCHQ5YV49G656JPE90AA80 and 01M9V0H93CC74JZ0B5AX8EGYFW on
# denkhaus/work#2095, 01M9VA8FJNZ9B1PXXD278CWTJQ and
# 01M9V284XWS4P2CAZ7F38YBC0A on #1696): a develop run the planner
# routed "Verification-only" (work#1994, two-branch-rule branch (b) —
# the item's acceptance criteria are met by PRE-EXISTING tree state,
# no referencing commit) concludes through the already_landed_park
# node: blocked(parked), claim pinned, carrying the planner's evidence
# note (`criteria met, no fix commit: <item key>; per criterion: ...
# PASS ...`). The old shape ran this run through the trivial mass and
# REFUSED it — the refusal released the claim (the work#1300 burn
# again: #1696 and #2095 each re-claimed and re-parked), settled the
# verdict, and left the run standing parked OUTSIDE every queue (the
# plain merge anti-join hides a settled park, the closing worklists
# read enabled/verified only, the settle sweeps guard on the item's
# closed state). This class gives the shape the work#1419 treatment:
# a verdict-less run carrying the note parks DIRECTLY, LLM-free, with
# the matched note VERBATIM as the verdict rationale (the claim stays
# pinned), and the parked re-entry is UNGATED like the already-landed
# park — the note is EVIDENCE, never the verdict: whether each
# criterion really holds in the tree is the agent pass's blocked
# review (the packet carries the note in its context), whose
# merge=verified proposal rides the existing chain to the close.
# The note prefix is the only trigger (the work#1419 prefix
# discipline); the fast path never verifies criteria itself and never
# auto-closes from the note.
#
# FACT FAILURE DISCIPLINE (user decision 2026-11-01): a door call that
# fails FAILS THE STAGE — exit non-zero, the engine retries; never
# absorb a failed read or write.

use ../../../scripts/lib/fact_head.nu [parse-head, head-of]
use ../../../scripts/lib/terminal_status.nu [is-human-needed-kind, is-finished-park]
use ../../../scripts/lib/lap_transport.nu [
    routed-notes, has-already-landed-note, already-landed-note-of, packets-note
    has-verification-only-note, verification-only-note-of
]
use ../../../scripts/lib/work_channel.nu [
    server, cli, observation-list-argv, observation-record-argv, work-radius-argv, work-show-argv, work-comments-argv, read-queue-hard, mark-run-hard, emit-envelope, title-own-run
]

const CALLER = 'adjudicator-fast-path'
const FIELD = 'merge'
const WORKFLOW = 'develop'
const GRAPH = '.fabro/workflows/adjudicator/workflow.fabro'

# The lap's batch size (denkhaus/work#1778, operator decision
# 2026-11-29): one lap emits at most this many packets, and the queue
# keeps the rest for the next slot. The value is the adjudicate node's
# x.batch_size in the workflow graph — the one place it is declared.
# The agent pass works one packet per firing, so the batch stays below
# the node's max_visits and the firing budget is never reached.
export def batch-size [graph: string]: nothing -> int {
    let text = (open --raw $graph)
    let hits = ($text | parse --regex 'x\.batch_size=(?<size>\d+)')
    if ($hits | is-empty) {
        error make {msg: $"($CALLER): no x.batch_size in ($graph)"}
    }
    let size = ($hits.0.size | into int)
    if $size < 1 {
        error make {msg: $"($CALLER): x.batch_size must be at least 1, got ($size)"}
    }
    $size
}

# Pure: the batch cut. A queue longer than the batch keeps its first
# `batch` packets and reports how many stay in the queue for the next
# slot; a queue within the batch passes through unchanged.
export def cap-batch [packets: list<any>, batch: int]: nothing -> record {
    let total = ($packets | length)
    let remaining = (if $total > $batch { $total - $batch } else { 0 })
    {packets: (if $remaining > 0 { $packets | first $batch } else { $packets }), remaining: $remaining}
}

# The routed note classes (work#1146) and the already-landed trigger
# (work#1419) live in the lap-transport module (work#2126): one head
# registry, one reader library — a new routed class joins the module's
# ROUTED_NOTE_FACTS plus the recording stage's `fact=<name>` head,
# never a local list here. This stage reads `routed-notes`,
# `has-already-landed-note`, and `already-landed-note-of` from there.

# Pure: every note's text — the packet context the agent pass reads
# when it runs (unclassified notes ride along, they never trigger).
# Deferred records ride NOWHERE (work#1775: the triager owns their
# disposition).
def note-texts [observations: list<any>]: nothing -> list<string> {
    $observations | where {|o| $o.category == "note"} | get text
}

# Pure: the FIRST of the run's observations carrying the planner's
# The agent-pass packet: one shape, built at both arms (the parked
# re-entry and the pending escalation differ only in verdict and
# precomputed inputs).
def packet [
    run_id: string,
    work_item: string,
    verdict: string,
    painpoints: list<string>,
    routed: list<string>,
    observations: list<any>,
    radius_items: int,
    has_pr: bool,
    comments: any = null,
]: nothing -> record {
    {
        run_id: $run_id,
        work_item: (null-if-empty $work_item),
        verdict: $verdict,
        painpoints: $painpoints,
        routed_notes: $routed,
        notes: (note-texts $observations),
        radius_items: $radius_items,
        has_pull_request: $has_pr,
        # The pre-fetched answer channel (work#1854): the parked
        # re-entry's item comments, [] when the channel is empty, null
        # when the pre-fetch failed (the agent reads the live door
        # then). Pending-escalation packets carry null — no answer is
        # expected on them.
        comments: $comments,
    }
}

# Pure: the DISTINCT painpoints of a run's observations — dedupe on the
# machine head (line one): an engine retry of the reporter re-records
# the first fact, and the consumer collapses (the grilled keyed form).
# Notes never trigger; DEFERRED records never trigger either
# (work#1775 — postponed follow-on work is the triager's disposition,
# never a verdict input); prose without a head counts once by its text.
def distinct-painpoints [observations: list<any>]: nothing -> list<string> {
    let painpoints = ($observations | where {|o| $o.category == "painpoint"})
    mut seen = []
    mut kept = []
    for painpoint in $painpoints {
        let head = (parse-head $painpoint.text)
        let key = (if $head != null { head-of $head } else { $painpoint.text })
        if not ($key in $seen) {
            $seen = ($seen | append $key)
            $kept = ($kept | append $painpoint.text)
        }
    }
    $kept
}

# One run's observation records through the read door (HARD: a failed
# read fails the stage).
def read-observations [run_id: string]: nothing -> list<any> {
    let srv = (server $CALLER)
    let res = (cli $CALLER (observation-list-argv $srv $run_id))
    if $res.exit_code != 0 {
        print -e $"($CALLER): observation list failed for ($run_id): ($res.stderr | str trim | str substring 0..240)"
        exit 1
    }
    let parsed = (try { $res.stdout | from json } catch { null })
    if ($parsed | describe | str starts-with "record") {
        $parsed | get -o observations | default []
    } else { [] }
}

# The work item's closure radius through the read door: the OPEN work
# items linked to the item's observations. [] when the run claims no
# work item. The project rides the queue entry (work#1113) — never a
# hardcoded project id. HARD on transport failure.
def read-radius [project: string, work_item: string]: nothing -> list<any> {
    if ($work_item | is-empty) { return [] }
    let srv = (server $CALLER)
    let res = (cli $CALLER (work-radius-argv $srv $project $work_item))
    if $res.exit_code != 0 {
        print -e $"($CALLER): work radius failed for ($work_item): ($res.stderr | str trim | str substring 0..240)"
        exit 1
    }
    let parsed = (try { $res.stdout | from json } catch { null })
    if ($parsed | describe | str starts-with "record") {
        $parsed | get -o radius | default []
    } else { [] }
}

# One work item's comments through the read door (denkhaus/work#1854):
# the ANSWER CHANNEL pre-fetched for a parked re-entry's packet, so a
# slow tracker cannot force the agent pass to read the comments door
# live (the 30s-timeout blind re-park). SOFT by design — unlike the
# radius/show reads, a failed or unparseable comments read degrades to
# null and the agent falls back to the live door: this pre-fetch
# exists precisely because the door can be slow, and a slow door must
# never fail the sweep. [] (an empty answer channel) is a SUCCESS
# answer, distinct from null (the pre-fetch failed).
def read-comments [project: string, work_item: string]: nothing -> any {
    if ($work_item | is-empty) { return null }
    let srv = (server $CALLER)
    let res = (cli $CALLER (work-comments-argv $srv $project $work_item))
    if $res.exit_code != 0 {
        print -e $"($CALLER): comments pre-fetch failed for ($work_item) \(soft\): ($res.stderr | str trim | str substring 0..240)"
        return null
    }
    let parsed = (try { $res.stdout | from json } catch { null })
    if ($parsed | describe | str starts-with "record") {
        $parsed | get -o comments | default []
    } else { null }
}

# One work item's updatedAt through the read door (work#1523): the
# freshness half of the parked re-entry gate. Null when the record
# carries no updatedAt — the fail-safe direction: an undatable item
# never counts as fresh. HARD on transport failure.
def read-item-updated [project: string, work_item: string]: nothing -> any {
    if ($work_item | is-empty) { return null }
    let srv = (server $CALLER)
    let res = (cli $CALLER (work-show-argv $srv $project $work_item))
    if $res.exit_code != 0 {
        print -e $"($CALLER): work show failed for ($work_item): ($res.stderr | str trim | str substring 0..240)"
        exit 1
    }
    let parsed = (try { $res.stdout | from json } catch { null })
    if ($parsed | describe | str starts-with "record") {
        $parsed | get -o updatedAt | default null
    } else { null }
}

# Pure (work#1523): whether the claimed item moved AFTER the run
# completed — the operator's answer is the expected mover, and a
# re-park writes run observations, never the item, so the gate cannot
# feed itself. Either half missing or unparseable reads as NOT fresh
# (the budget-burn loop is the worse failure mode).
def item-moved-after-run [item_updated: any, completed_at: any]: nothing -> bool {
    if ($item_updated == null) or ($completed_at == null) { return false }
    let moved = (try { $item_updated | into datetime } catch { null })
    let done = (try { $completed_at | into datetime } catch { null })
    if ($moved == null) or ($done == null) { return false }
    $moved > $done
}

# One verdict write through the door (HARD: a failed mark fails the
# stage — the engine retries the whole sweep; marks are idempotent at
# the fold, a re-sweep is gap-safe). The wrapper is the shared policy
# (#1132); this alias carries the script's FIELD. mark-run-hard answers
# whether the verdict wrote (false on the verdict door's settled
# answer, work#2171 — the benign skip); the sweep's marks need no
# caller-side handling beyond the skip mark-run-hard already did. The
# optional note is
# the park's WHY (work#1419 fold): mark-run-hard carries it verbatim
# onto the verdict-rationale channel — an empty note keeps the bare
# verdict.
def mark-run [run_id: string, verdict: string, note: string = '']: nothing -> bool {
    mark-run-hard $CALLER $FIELD $run_id $verdict $note
}

def main [--smoke]: nothing -> nothing {
    let entries = (read-queue-hard $CALLER $FIELD $WORKFLOW)

    mut packets = []
    mut marked_enabled = []
    mut marked_refused = []
    mut parked_human = []
    mut parked_landed = []
    mut parked_verification = []
    mut skipped_parked = []
    mut parked_waiting = []
    mut parked_sweep = []
    mut skipped_zero_work = []
    for entry in $entries {
        let run_id = $entry.run.id
        let work_item = ($entry | get -o work_item | default '')
        let project = ($entry | get -o project | default '')
        let has_pr = ($entry.run | get -o pull_request | default null) != null

        if $entry.verdict == "parked" {
            # work#1523: the parked re-entry gate. An item-carrying
            # parked run re-enters ONLY when the item moved after the
            # run completed — the operator's answer channel is the
            # expected mover. Re-servicing an unanswered fork every
            # pass burned the agent node's firing budget (30 re-parks
            # of one frozen packet) and the tracker quota. A re-park
            # writes run observations, never the item, so the gate
            # cannot feed itself. Item-less parked runs stay ungated
            # (no item channel exists to read).
            let completed_at = ($entry.run | get -o timestamps | default {} | get -o completed_at | default null)
            let item_updated = (read-item-updated $project $work_item)
            let observations = (read-observations $run_id)
            # work#1968: the already-landed park is the ONE gated shape
            # that re-enters regardless of item movement — the agent
            # pass's blocked review verifies it against the tree and
            # settles it with merge=verified (the run then leaves the
            # queue, so the re-entry is bounded by the review itself).
            # work#2163: the verification-only park joins that set —
            # the planner's criteria-met note is EVIDENCE the blocked
            # review judges, never a verdict the gate may starve. The
            # gate cannot feed itself for every other park: the
            # operator's comment stays the mover.
            let landed = (has-already-landed-note $observations)
            let verification_only = (has-verification-only-note $observations)
            let gated = (not ($work_item | is-empty)) and (not (item-moved-after-run $item_updated $completed_at)) and (not $landed) and (not $verification_only)
            # work#1953: the parked sweep surface — EVERY parked entry
            # the queue holds (gated AND re-entered alike) rides the
            # adjudication record with the claim's item/project for the
            # settle stage's stale-park sweep. The direct parks below
            # (human-needed, already-landed) were PENDING at read time
            # and join NEXT lap's sweep. work#2171: the already-landed
            # shape signal left the surface with the no_filing triage
            # arm it fed — the sweep's disposition keys on the item's
            # closed state alone.
            $parked_sweep = ($parked_sweep | append {
                run_id: $run_id,
                work_item: (null-if-empty $work_item),
                project: (null-if-empty $project),
            })
            if $gated {
                $parked_waiting = ($parked_waiting | append $run_id)
                continue
            }
            $skipped_parked = ($skipped_parked | append $run_id)
            # work#1854: the parked re-entry's packet carries the
            # pre-fetched comments (the answer channel) — the agent
            # reads the answer from the packet, never the live door,
            # so a slow tracker cannot force a blind re-park.
            $packets = ($packets | append (packet $run_id $work_item "parked" (distinct-painpoints $observations) (routed-notes $observations) $observations (read-radius $project $work_item | length) $has_pr (read-comments $project $work_item)))
            continue
        }

        let terminal_kind = ($entry.run | get -o lifecycle | get -o status | get -o kind | default '')
        if (is-human-needed-kind $terminal_kind) {
            # work#1072 (stage-F design consequence, grilled 2026-11-05):
            # the run itself asks for a human — the deadlock exit means a
            # decision pends. Park directly, LLM-free: the park needs no
            # judgment; the operator answers through the work-item
            # comment channel; the next passes re-enter (parked stays
            # queued) and the agent pass verdicts once answered.
            # work#1419 fold: the decision request's own reason (the
            # work#1418 projection surface, lifecycle.error.message)
            # rides the park verbatim when the queue entry carries one;
            # absent or blank keeps the bare verdict — never invented
            # prose.
            let reason = ($entry.run | get -o lifecycle | default {} | get -o error | default {} | get -o message | default '' | str trim)
            mark-run $run_id "parked" $reason
            $parked_human = ($parked_human | append $run_id)
            continue
        }

        let observations = (read-observations $run_id)
        if (has-already-landed-note $observations) {
            # work#1419 (operator decision 2026-11-17): the planner's
            # already-landed evidence note IS the verdict — park,
            # LLM-free, before any painpoint/radius escalation (the
            # worktree verification already happened). `parked` holds
            # the claim (the reconciler releases only a refused
            # verdict), so the item waits PINNED for the operator to
            # close it citing the note or release it with new info; no
            # skip either — the parked run re-enters every pass. The
            # old shape refused these runs, releasing the claim every
            # lap (the work#1300 burn). work#1419 fold: the MATCHED
            # note rides the park VERBATIM as the verdict rationale
            # (the mark-run note) — the operator reads the exact
            # evidence, never a bare enum park.
            let landed_note = (already-landed-note-of $observations | default '')
            mark-run $run_id "parked" $landed_note
            $parked_landed = ($parked_landed | append $run_id)
            continue
        }
        if (has-verification-only-note $observations) {
            # work#2163: the verification-only park (work#1994's route,
            # the live 2026-12-15 shape) parks DIRECTLY, LLM-free — the
            # planner's criteria-met note rides the park VERBATIM as
            # the verdict rationale. The claim stays pinned (parked
            # holds it; the old shape ran these runs into the
            # trivial-mass refusal, which released the claim and left
            # the park standing outside every queue). The park re-enters
            # UNGATED next lap (the gate above) and the agent pass's
            # blocked review verifies the note's per-criterion evidence
            # against the tree — the note is evidence, never the
            # verdict; the fast path never auto-closes from it.
            let verification_note = (verification-only-note-of $observations | default '')
            mark-run $run_id "parked" $verification_note
            $parked_verification = ($parked_verification | append $run_id)
            continue
        }
        let painpoints = (distinct-painpoints $observations)
        let routed = (routed-notes $observations)
        if ($work_item | is-empty) and (not $has_pr) and ($routed | is-empty) {
            # work#2171 (ADR-0061 decision 5): the zero-work shape — no
            # claimed item, no pull request, no routed marker. The run
            # delivered nothing and the deterministic plane owns the
            # class (the fire-time grant guards, work#2169, make it
            # unrepresentable on new flow). SKIP: no packet — the LLM
            # pass judges content, never the mechanical no-PR shape the
            # 2026-12-11 lap burned its budget re-refusing — and no
            # refused mark — the refusal would settle nothing but the
            # queue read and release a claim that was never held. The
            # backlog parks stand for the operator (ADR-0057). The
            # routed classes stay exempt above: the lane-drained filing
            # is a worklist concern, not a zero-work verdict.
            $skipped_zero_work = ($skipped_zero_work | append $run_id)
            continue
        }
        let radius_count = (read-radius $project $work_item | length)
        if ($painpoints | is-empty) and ($routed | is-empty) and $radius_count == 0 {
            # The trivial mass: mark directly, no LLM call.
            # work#2155: a finished park (a blocked run the queue now
            # admits) never takes the LLM-free `enabled` — the merger's
            # worklist keeps the terminal set, so an enabled park would
            # leave every queue unmerged. The pull-request shape goes to
            # the agent pass; the no-pull-request shape here carries a
            # claimed item (the zero-work shape skipped above), a real
            # failed lap the queue must settle: refused releases nothing
            # the reconciler's failed-family arm has not already
            # released pre-verdict (work#1620), and the refusal is what
            # keeps the entry from stranding in the worklist.
            let blocked_reason = ($entry.run | get -o lifecycle | default {} | get -o status | default {} | get -o blocked_reason | default null)
            if $has_pr and (is-finished-park $terminal_kind $blocked_reason) {
                $packets = ($packets | append (packet $run_id $work_item "pending" $painpoints $routed $observations $radius_count $has_pr))
            } else if $has_pr {
                mark-run $run_id "enabled"
                $marked_enabled = ($marked_enabled | append $run_id)
            } else {
                mark-run $run_id "refused"
                $marked_refused = ($marked_refused | append $run_id)
            }
        } else {
            $packets = ($packets | append (packet $run_id $work_item "pending" $painpoints $routed $observations $radius_count $has_pr))
        }
    }

    # The batch cap (denkhaus/work#1778): a queue larger than one lap's
    # batch is normal. This lap takes the first packets, the rest stay
    # in the queue (the anti-join keeps them), and the next slot
    # continues. Nothing is refused and no budget is exhausted.
    let batch = (batch-size $GRAPH)
    let capped = (cap-batch $packets $batch)
    $packets = $capped.packets
    let remaining = $capped.remaining
    let more = (if $remaining > 0 { $"; \(($remaining)) more in the queue, next slot continues" } else { '' })

    # The pass title (#1159 follow-through): the sweep shape lands on
    # the board tile — the operator reads what THIS pass did without
    # opening the run, the parked classes named (work#1419: the park is
    # the attention signal). Advisory (work_channel::title-own-run).
    title-own-run $CALLER $"Adjudicator: marked \(($marked_enabled | length)\) enabled, \(($marked_refused | length)\) refused; \(($packets | length)\) packet\(s\); \(($parked_human | length)\) human-needed + \(($parked_landed | length)\) already-landed + \(($parked_verification | length)\) verification-only parked; \(($parked_waiting | length)\) parked waiting; \(($skipped_zero_work | length)\) zero-work skipped($more)"
    print $"($CALLER): marked \(($marked_enabled | length)\) enabled, \(($marked_refused | length)\) refused; \(($packets | length)\) packet\(s\) for the agent pass; \(($parked_human | length)\) human-needed + \(($parked_landed | length)\) already-landed parked; \(($parked_verification | length)\) verification-only parks \(work#2163\); \(($parked_waiting | length)\) parked waiting \(work#1523\); \(($skipped_zero_work | length)\) zero-work skipped \(work#2171\); \(($parked_sweep | length)\) parked sweep entries \(work#1953\)"

    # The packet-list contract (work#1615): the reconcile stage after
    # the agent pass classifies exactly THESE runs from the queue
    # doors — the machine-head note is its worklist. HARD: a failed
    # record fails the stage (the idempotent retry re-writes it; the
    # reconcile reads the LAST note). Recorded only when packets exist
    # — the empty-queue route never reaches the agent pass.
    if ($packets | is-not-empty) {
        let packet_ids = ($packets | get run_id)
        let srv = (server $CALLER)
        let res = (cli $CALLER (observation-record-argv $srv 'note' ((packets-note $packet_ids).text)))
        if $res.exit_code != 0 {
            print -e $"($CALLER): packets-emitted record failed: ($res.stderr | str trim | str substring 0..240)"
            exit 1
        }
    }

    let adjudication = {
        packets: $packets,
        marked_enabled: $marked_enabled,
        marked_refused: $marked_refused,
        parked_human_needed: $parked_human,
        parked_already_landed: $parked_landed,
        # work#2163: the verification-only parks (the criteria-met
        # note) — parked LLM-free, re-entering ungated for the agent
        # pass's blocked review.
        parked_verification_only: $parked_verification,
        parked_reentered: $skipped_parked,
        parked_waiting: $parked_waiting,
        # work#1953: the stale-park sweep surface for the settle stage —
        # every parked entry the queue holds, with the claim's
        # item/project.
        parked_sweep: $parked_sweep,
        # work#2171: the zero-work shapes (no claimed item, no pull
        # request) the sweep skipped — never packeted, never refused,
        # the operator's backlog doors own them.
        skipped_zero_work: $skipped_zero_work,
        batch_size: $batch,
        remaining_in_queue: $remaining,
    }
    # work#1953: a queue holding ONLY gated parked runs (the
    # pre-settle-era orphan shape — no packets, nothing for the agent
    # pass) routes the sweep label: the settle stage must see the parks
    # or they never settle. GRAPH CONTRACT, byte-for-byte.
    let label = (if ($packets | is-empty) {
        if ($parked_sweep | is-empty) { "Queue empty" } else { "Parks pending sweep" }
    } else { "Runs pending adjudication" })
    emit-envelope $label 'adjudication' $adjudication $smoke
}

# Pure: null for an empty work-item string, the string otherwise (the
# packet shape stays JSON-clean).
def null-if-empty [value: string]: nothing -> any {
    if ($value | is-empty) { null } else { $value }
}
