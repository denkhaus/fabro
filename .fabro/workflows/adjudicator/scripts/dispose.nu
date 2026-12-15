#!/usr/bin/env nu
# The adjudicator dispose stage (denkhaus/work#2176, ADR-0061 decision
# 5): the DETERMINISTIC validator between the agent pass's
# recommendation and the verdict write. The adjudicate stage JUDGES
# CONTENT and proposes — this stage validates the proposal's STRUCTURE
# and CONSISTENCY by rule, marks the proposed verdict on pass through
# the verdict door, and routes a failed proposal to the OPERATOR
# disposition: NO mark, NO retry loop, the validation failure recorded
# as the reason.
#
# The content truth stays the LLM's judgment — this stage never
# re-decides. It checks the shape of the proposal and its mechanical
# agreement with the fold the doors already serve. The verdict door's
# transition table (work#2172, `verdict_grammar.rs`) stays the final
# legality net: a `verdict_settled` answer drops the packet benignly
# (the established #965 tolerance, work#2171), never a stage failure,
# never a retry.
#
# INPUT (stdin_source="context.output.recommendation"): the adjudicate
# stage's structured proposal —
#
#   {
#     "run":         "<target run id>",
#     "verdict":     "parked" | "enabled" | "refused" | "verified",
#     "why":         "<the rationale — rides the verdict note on pass>",
#     "criteria":    [{"claim": "...", "source": "..."}, ...],
#     "tree_checks": ["...", ...]   (the verified proposal's evidence)
#   }
#
# THE RULE TABLE (the one home of the dispose contract; each rule is
# data — id, the verdicts it applies to, and why — and the dispatcher
# below implements the checks; every arm is pinned by dispose-smoke.nu):
#
#   id                                  applies    the check
#   ----------------------------------- ---------- ------------------------
#   recommendation-present              all        the record parses as a
#                                                  proposal naming a
#                                                  ULID-shaped target and
#                                                  a verdict
#   verdict-in-grammar                  all        the verdict is one of
#                                                  the door's four
#   criteria-cited                      all        criteria is a non-empty
#                                                  list of {claim, source}
#                                                  records, claim and
#                                                  source non-blank
#   verified-requires-tree-checks       verified   tree_checks non-empty,
#                                                  entries non-blank (the
#                                                  adjudicate stage ran
#                                                  the tool checks — the
#                                                  evidence rides the
#                                                  proposal)
#   verified-requires-landed-note       verified   the target carries
#                                                  the planner's
#                                                  `already landed:` note
#                                                  (verified is the
#                                                  landed-evidence
#                                                  class: the planner
#                                                  note OR the lap's
#                                                  landed-evidence note
#                                                  for the item, OR the
#                                                  lap's blob-review-
#                                                  evidence note for
#                                                  the item — the
#                                                  work#2213 class plus
#                                                  the blob spelling —
#                                                  OR the planner's
#                                                  verification-only
#                                                  note on the target,
#                                                  work#2163: the
#                                                  criteria-met record
#                                                  the blocked review
#                                                  judged)
#   verified-refuses-merged-pr          verified   the fold says landed
#                                                  work exists through
#                                                  the merge flow (the
#                                                  queue decoration's PR
#                                                  state is merged) — the
#                                                  item's close belongs
#                                                  to the closable flow,
#                                                  never a second vouch
#   refused-requires-review-evidence    refused    at least one criterion
#                                                  names evidence beyond
#                                                  the packet summary
#                                                  (source != 'packet'),
#                                                  and no claim reasons
#                                                  from the mere absence
#                                                  of a pull request
#                                                  (work#2171's ban — the
#                                                  mechanical shape
#                                                  belongs to the plane)
#   parked-requires-fork-note           parked     the lap carries the
#                                                  `parked-fork: <run>`
#                                                  operator question
#                                                  (the settle filter's
#                                                  drop for the parked
#                                                  class)
#   enabled-requires-pull-request       enabled    the queue decoration
#                                                  carries a pull request
#                                                  (the with-PR verdict
#                                                  grammar — a PR-less
#                                                  enabled strands)
#   landed-note-refuses-enabled         enabled    the fast path parks
#                                                  already-landed work,
#                                                  never enables it — an
#                                                  enabled proposal on a
#                                                  landed-note target is
#                                                  the fold contradiction
#
# The fold reads fail OPEN when the queue entry is missing (the run
# settled in the race window — the door decides): only the PR-state and
# pull-request rules read the queue, and a missing entry passes them.
#
# ON PASS: one mark through mark-run-hard (the door's transition table
# behind it), the proposal's `why` riding the verdict-note channel —
# exactly one verdict per packet, the fresh queue read drops it at the
# settle filter. A verified mark needs no close here: the closing pass
# lands the verified close on its own worklist every lap (the work#2122
# retry became the primary path — the agent can no longer vouch and
# close in one breath).
#
# ON FAIL: one `dispose-refused: <run> — <rule>: <detail> (proposed
# <verdict>)` note on the lap (HARD — a failed record fails the stage),
# no mark, and the packet routes onward: the settle filter drops it for
# THIS lap (the head joined the settling set), the run re-enters as a
# packet next lap with the failure note riding its context. The rule
# list evaluates IN ORDER, structural rules first; the FIRST failure is
# the disposition.
#
# Edge case: a proposal whose record names NO run id dispositions with
# an `unknown` target — the reason note carries no ULID, the settle
# filter keeps serving the packet (fail-open per note), and the loop's
# no-progress guard bounds the lap.
#
# Routing (GRAPH CONTRACT, byte-for-byte): every consumed packet —
# marked, dispositioned, or settled-skipped — routes "Disposed, next"
# to the settle filter, which re-serves the remaining batch or routes
# onward itself (the list-end labels are settle's alone now).
#
# ROUTING (the two failure classes, decided 2026-12-12 after run
# 01M9NY44G8R0QVV357Y5GYXEFM):
#   - TRANSPORT/door failures — no recommendation on stdin, a failed
#     door read, a hard mark failure — fail the STAGE (exit 1). The
#     graph's `outcome=failed` edge soft-exits the lap; the queue stays
#     and the next pass re-enters (gap-safe). There is nothing to
#     disposition: a dispose-refused note needs a proposal, and the
#     packet's content is intact and pending.
#   - RULE failures — a proposal that ARRIVED and failed validation —
#     never fail the stage: the dispose-refused note is the operator
#     disposition, the packet drops for this lap, the sweep continues.
# The design text and the pins (dispose-smoke, the fork pin) carry both
# classes; the graph states the failed route explicitly.
#
# Fact-failure discipline: a failed door read/write or a missing stdin
# record fails the stage (exit 1, the engine retries); a malformed
# RECOMMENDATION is rule 1's disposition, never a stage failure.

use ../../../scripts/lib/lap_transport.nu [
    has-already-landed-note, has-in-lap-landed-evidence, has-verification-only-note, parked-fork-runs,
    dispose-refused-note, is-ulid
]
use ../../../scripts/lib/work_channel.nu [
    server, cli, observation-list-argv, observation-record-argv,
    read-queue-hard, entries-from, mark-run-hard, emit-envelope
]

const CALLER = 'adjudicator-dispose'
const FIELD = 'merge'
const WORKFLOW = 'develop'

# THE RULE TABLE as data: id, the verdicts the rule applies to ('all'
# for the structural rules), and the contract sentence the smoke pins.
const RULES = [
    {id: 'recommendation-present', applies: 'all', why: 'the proposal parses as a record naming a ULID-shaped target and a verdict'}
    {id: 'verdict-in-grammar', applies: 'all', why: 'the proposed verdict is one of the four verdicts the door writes'}
    {id: 'criteria-cited', applies: 'all', why: 'the proposal cites what it checked: non-empty criteria of claim+source records'}
    {id: 'verified-requires-tree-checks', applies: 'verified', why: 'the per-criterion evidence rides the proposal (tree reads or the blob-diff review)'}
    {id: 'verified-requires-landed-note', applies: 'verified', why: 'verified is the landed-evidence class — the planner note on the target (the already-landed note or the verification-only note, work#2163), the lap landed-evidence note for the item (work#2213), or the lap blob-review-evidence note for the item'}
    {id: 'verified-refuses-merged-pr', applies: 'verified', why: 'the fold says landed work exists through the merge flow — no second vouch'}
    {id: 'refused-requires-review-evidence', applies: 'refused', why: 'the refusal names evidence beyond the packet summary and never reasons from the missing pull request'}
    {id: 'parked-requires-fork-note', applies: 'parked', why: 'the lap carries the parked-fork operator question before the park writes'}
    {id: 'enabled-requires-pull-request', applies: 'enabled', why: 'the with-PR verdict grammar — a PR-less enabled strands'}
    {id: 'landed-note-refuses-enabled', applies: 'enabled', why: 'the class table parks landed work, never enables it'}
]

# The work#2171 ban as tokens: a refusal claim matching one of these
# reasons from the mere absence of a pull request — the mechanical
# no-PR shape belongs to the deterministic plane.
const NO_PR_TOKENS = ['no pull request' 'without a pull request' 'lacks a pull request' 'pull request is missing']

# One rule check: null = pass, a string detail = the failure. The
# dispatcher implements the RULES table's arms; `entry` is the fresh
# queue decoration for the target run (null when it does not list),
# `target_observations` the target run's records, `own_observations`
# the lap's.
def rule-fails [
    id: string,
    rec: any,
    entry: any,
    target_observations: list<any>,
    own_observations: list<any>
]: nothing -> any {
    match $id {
        'recommendation-present' => {
            if not ($rec | describe | str starts-with 'record') {
                return 'the stage output is not the recommendation record'
            }
            let run = ($rec | get -o run | default '' | str trim)
            if ($run | is-empty) {
                return 'the proposal names no target run'
            }
            if not (is-ulid $run) {
                return ($'the target is not a run id: ($run)')
            }
            if (($rec | get -o verdict | default '') | is-empty) {
                return 'the proposal names no verdict'
            }
            null
        }
        'verdict-in-grammar' => {
            let verdict = ($rec | get -o verdict | default '')
            if $verdict not-in ['parked' 'enabled' 'refused' 'verified'] {
                return ($verdict + ' is not in the door grammar: parked, enabled, refused, verified')
            }
            null
        }
        'criteria-cited' => {
            let criteria = ($rec | get -o criteria | default [])
            # A JSON array of same-shaped objects parses as a nu TABLE
            # (heterogeneous or empty arrays stay a list) — both
            # spellings are the one valid answer.
            let shape = ($criteria | describe)
            if not (($shape | str starts-with 'list') or ($shape | str starts-with 'table')) {
                return 'the proposal cites no criteria'
            }
            if ($criteria | is-empty) {
                return 'the proposal cites no criteria'
            }
            for criterion in $criteria {
                if not ($criterion | describe | str starts-with 'record') {
                    return 'a criterion is not a {claim, source} record'
                }
                if (($criterion | get -o claim | default '') | str trim | is-empty) {
                    return 'a criterion carries no claim'
                }
                if (($criterion | get -o source | default '') | str trim | is-empty) {
                    return 'a criterion names no source'
                }
            }
            null
        }
        'verified-requires-tree-checks' => {
            let checks = ($rec | get -o tree_checks | default [])
            let shape = ($checks | describe)
            if not (($shape | str starts-with 'list') or ($shape | str starts-with 'table')) {
                return 'the verified proposal carries no tree-check evidence'
            }
            if ($checks | is-empty) {
                return 'the verified proposal carries no tree-check evidence'
            }
            for check in $checks {
                if (($check | str trim) | is-empty) {
                    return 'a tree check is blank'
                }
            }
            null
        }
        'verified-requires-landed-note' => {
            # work#2213: verified is the LANDED-EVIDENCE class — EITHER
            # the planner's already-landed note on the target
            # (work#1419/#1968) OR the lap's own landed-evidence note
            # for the packet's item (the tree check's record, or the
            # blob-diff review note for a patch that exists ONLY as
            # checkpoint blobs — no commit, no pull request). work#2163
            # adds the planner's verification-only note on the target as
            # the third planner-evidence source: the criteria-met record
            # the blocked review judged per criterion (the packet's
            # evidence note for the class the fast path parks — without
            # it the verified proposal bounces to the operator and the
            # item never closes). The work#2165 protection is untouched:
            # every source is a recorded observation, never assertion,
            # and the item reference binds the LAP's evidence to THIS
            # packet (the planner notes ride the target's own claim).
            if (has-already-landed-note $target_observations) {
                return null
            }
            if (has-verification-only-note $target_observations) {
                return null
            }
            let item = ($entry | default {} | get -o work_item | default '')
            if (has-in-lap-landed-evidence $own_observations $item) {
                return null
            }
            return 'the target carries no already-landed note and the lap records no landed or blob-review evidence for the item — verified is the landed-evidence class only'
        }
        'verified-refuses-merged-pr' => {
            let entry_or_null = ($entry | default null)
            if $entry_or_null == null {
                # Fail-open: the run does not list — the race window;
                # the door decides.
                return null
            }
            # The pull request rides the entry's run decoration.
            let state = ($entry_or_null | get -o run | default {} | get -o pull_request | default {} | get -o state | default '')
            if $state == 'merged' {
                return 'the fold says landed work exists — the pull request is already merged, the closable flow owns the close'
            }
            null
        }
        'refused-requires-review-evidence' => {
            let criteria = ($rec | get -o criteria | default [])
            let named = ($criteria | where {|c| ($c | get -o source | default 'packet') != 'packet'})
            if ($named | is-empty) {
                return 'the refusal names no review evidence beyond the packet summary'
            }
            for criterion in $criteria {
                let claim = ($criterion | get -o claim | default '' | str lowercase)
                for token in $NO_PR_TOKENS {
                    if ($claim | str contains $token) {
                        return ('the refusal reasons from the mere absence of a pull request (work#2171): ' + $token)
                    }
                }
            }
            null
        }
        'parked-requires-fork-note' => {
            let run = ($rec | get -o run | default '')
            if $run not-in (parked-fork-runs $own_observations) {
                return 'the lap carries no parked-fork note for this run — the operator question must be on the record first'
            }
            null
        }
        'enabled-requires-pull-request' => {
            # Fail-open when the entry is missing (the race window).
            let entry_or_null = ($entry | default null)
            if $entry_or_null == null {
                return null
            }
            # The pull request rides the entry's run decoration.
            let pr = ($entry_or_null | get -o run | default {} | get -o pull_request | default null)
            if $pr == null {
                return 'the target carries no pull request — enabled is the with-PR verdict'
            }
            null
        }
        'landed-note-refuses-enabled' => {
            if (has-already-landed-note $target_observations) {
                return 'the target carries the already-landed note — the class parks landed work, it never enables it'
            }
            null
        }
        _ => { null }
    }
}

# The rules the proposal must satisfy: the table filtered to 'all' plus
# the proposed verdict.
def applicable-rules [verdict: string]: nothing -> list<any> {
    $RULES | where {|r| ($r.applies == 'all') or ($r.applies == $verdict)}
}

# The target run's observation records through the read door (HARD: a
# failed read fails the stage). Empty when the run names no records.
def read-target-observations [run_id: string]: nothing -> list<any> {
    let srv = (server $CALLER)
    let res = (cli $CALLER (observation-list-argv $srv $run_id))
    if $res.exit_code != 0 {
        print -e $"($CALLER): observation list failed for ($run_id): ($res.stderr | str trim | str substring 0..240)"
        exit 1
    }
    let parsed = (try { $res.stdout | from json } catch { null })
    if ($parsed | describe | str starts-with 'record') {
        $parsed | get -o observations | default []
    } else { [] }
}

# The lap's OWN observation records (HARD): the parked-fork rule reads
# them.
def read-own-observations [own_run: string]: nothing -> list<any> {
    let srv = (server $CALLER)
    let res = (cli $CALLER (observation-list-argv $srv $own_run))
    if $res.exit_code != 0 {
        print -e $"($CALLER): observation list failed for the lap ($own_run): ($res.stderr | str trim | str substring 0..240)"
        exit 1
    }
    let parsed = (try { $res.stdout | from json } catch { null })
    if ($parsed | describe | str starts-with 'record') {
        $parsed | get -o observations | default []
    } else { [] }
}

# One disposition reason note on the lap (HARD: a failed record fails
# the stage — the idempotent retry re-writes it).
def record-disposition [run_id: string, rule: string, detail: string, verdict: string]: nothing -> nothing {
    let note = ((dispose-refused-note $run_id $rule $detail $verdict).text)
    let srv = (server $CALLER)
    let res = (cli $CALLER (observation-record-argv $srv 'note' $note))
    if $res.exit_code != 0 {
        print -e $"($CALLER): disposition record failed for ($run_id): ($res.stderr | str trim | str substring 0..240)"
        exit 1
    }
    print ($CALLER + ': dispositioned ' + $run_id + ' — ' + $rule + ': ' + $detail)
}

def main [--smoke]: nothing -> nothing {
    let own_run = ($env.FABRO_RUN_ID? | default '')
    if ($own_run | is-empty) {
        print -e $"($CALLER): FABRO_RUN_ID is not bound — every dispose write rides the lap"
        exit 1
    }
    let raw = (cat | str join | str trim)
    if ($raw | is-empty) {
        print -e $"($CALLER): stdin carried no recommendation — the adjudicate stage must write the FLAT context_updates key `output.recommendation` \(a nested `output` object resolves to nothing here; run 01M9NY44G8R0QVV357Y5GYXEFM taught it nested and the proposal never arrived\)"
        exit 1
    }
    # A malformed recommendation is rule 1's disposition, never a
    # transport failure: the agent's structured output drifted, the
    # validator answers with the operator disposition.
    let rec = (try { $raw | from json } catch { null })
    let is_record = (($rec | describe) | str starts-with 'record')

    # The fresh queue read (HARD): the PR-state fold rules' source, and
    # the target's decoration.
    let entries = (read-queue-hard $CALLER $FIELD $WORKFLOW)
    let run = (if $is_record {
        $rec | get -o run | default '' | str trim
    } else {
        ''
    })
    let entry = ($entries | where {|e| ($e | get -o run | default {} | get -o id | default '') == $run} | get -o 0 | default null)

    # The verdict drives the rule selection and the lazy reads.
    let verdict = (if $is_record {
        $rec | get -o verdict | default ''
    } else {
        ''
    })
    # The parsed proposal, echoed for the timeline: this line carries the
    # target ONLY when the flat context_updates key arrived — the wiring
    # proof the incident run's lap never printed (work#2176).
    print $"($CALLER): recommendation for ($run) — proposed ($verdict)"
    let needs_target_observations = $verdict in ['verified' 'enabled']
    let target_observations = (if ($run | is-empty) or (not $needs_target_observations) {
        []
    } else {
        read-target-observations $run
    })
    # work#2213: the lap's own observations serve the parked-fork rule
    # AND the verified rule's in-lap landed-evidence arm.
    let own_observations = (if $verdict in ['parked' 'verified'] {
        read-own-observations $own_run
    } else {
        []
    })

    # Evaluate the rule table IN ORDER; the FIRST failure is the
    # disposition.
    mut failure_rule = ''
    mut failure_detail = ''
    for rule in (applicable-rules $verdict) {
        let detail = (rule-fails $rule.id $rec $entry $target_observations $own_observations)
        if $detail != null {
            $failure_rule = $rule.id
            $failure_detail = $detail
            break
        }
    }

    if ($failure_rule | is-not-empty) {
        # ON FAIL: NO mark, NO retry — the operator disposition with the
        # validation failure as the reason. A proposal naming no run
        # dispositions with the unknown target (the note carries no
        # ULID; the settle filter keeps serving and the no-progress
        # guard bounds the lap).
        let target = (if ($run | is-empty) { 'unknown' } else { $run })
        let failure = {rule: $failure_rule, detail: $failure_detail}
        record-disposition $target $failure.rule $failure.detail $verdict
        emit-envelope 'Disposed, next' 'dispose' {
            run: $target,
            verdict: $verdict,
            marked: false,
            disposition: $failure,
        } $smoke
        return
    }

    # ON PASS: one mark through the verdict door — the proposal's `why`
    # rides the verdict-note channel (mark-run-hard records it). The
    # door's `verdict_settled` answer is the benign settled-skip: the
    # write is a no-op, the packet drops via the fresh queue read, no
    # disposition note records (another writer's verdict IS the record).
    let why = ($rec | get -o why | default '' | str trim)
    let wrote = (mark-run-hard $CALLER $FIELD $run $verdict $why)
    let outcome = (if $wrote { 'marked' } else { 'settled-skip — the door refused the write (work#2171)' })
    print $"($CALLER): ($run) — ($outcome)"
    emit-envelope 'Disposed, next' 'dispose' {
        run: $run,
        verdict: $verdict,
        marked: $wrote,
        disposition: null,
    } $smoke
}
