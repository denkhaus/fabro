#!/usr/bin/env nu
# The adjudicator settle stage (work#1906): the LLM-free filter between
# the agent pass's visits. The 2026-12-03 incident: the agent pass
# re-parked ONE run 18 times across 20 generations (25 mentions) — the
# prose advance rule (the work#1615 shape) did not hold for parks. This
# stage makes the per-lap settle mechanical: the engine feeds the fast
# path's adjudication record to stdin (stdin_source=
# "context.output.adjudication"); the stage reads its OWN lap's
# observation notes through the door — every `verdict:` and
# `parked-fork:` note names its settled run as the first ULID-shaped
# token — drops every packet whose run a note settled, and re-serves
# the filtered record. The agent can no longer SEE a settled packet.
#
# The queue-level behavior is untouched: parked runs re-enter NEXT lap
# (the settling notes live on this run only), and the reconcile stage
# stays the truth record — a hole (a packet the agent left unsettled)
# still takes the soft exit.
#
# The fresh-verdict filter (work#2165, operator evidence 2026-12-12):
# the note filter fails open per drifted note, and the live lap burned
# ELEVEN verdict notes on ONE run the pass had already settled —
# including a flip to merge=refused after the item had closed. The
# stage therefore ALSO re-reads the merge queue through the door (the
# same field/workflow the fast path froze the batch from) and drops
# every packet whose run no longer lists: a run the pass settled
# leaves the queue the moment its mark lands, so the drop is
# deterministic and note-independent. The dangerous shape dies with it:
# a wrong verdict on an already-settled run cannot be written, because
# the settled packet is no longer served. Parked runs still list and
# re-serve — their drop stays the parked-fork note (parked is not
# settled).
#
# The stale-park sweep (work#1953): the pre-settle-era parks are
# ORPHANED — a parked run outside the iteration set (the work#1523 gate
# excluded it, or its frozen question predates the machinery) never
# re-enters, so no lap ever settles it and it blocks its own deletion
# (ADR-0057: parks are never deletable, force ignored). The fast path
# rides every parked entry the queue holds on the record's
# `parked_sweep` surface; THIS stage sweeps it with a context-dependent
# decision per run, LLM-free (no manual disposition):
#
#   1. The claimed item OPEN      -> untouched (the question may be live).
#   2. The claimed item CLOSED    -> the run settles: merge=refused (the
#      automatic unpark/unblock — the refusal frees the queue and the
#      work reconciler releases the claim; the item's close disposition
#      IS the answer), and the run resolves through the run-resolve door
#      (idempotent on terminal targets).
#   3. No claimed item -> no signal, untouched.
#
#   work#2171 (ADR-0061 decision 5) retired the sweep's no_filing triage
#   arm (work#1953's second half): the already-landed shape's records no
#   longer settle no_filing through the manage door. The arm existed to
#   make the parks of runs that produced nothing deletable immediately —
#   deletion is the OPERATOR's action (ADR-0057, ADR-0061 decision 6
#   defers the reaper), and record dispositions are the triager's
#   jurisdiction (ADR-0044's one-owner rule, unbroken now). The
#   observation_triage grant left the workflow's [run.grants] with the
#   arm; the refusal and the resolve stay (the close disposition IS the
#   answer, and the resolve is the only door that un-blocks the run).
#
# The sweep is idempotent per lap: each settlement records its
# `verdict:` rationale note LAST (after the mark and the resolve — a
# retry before the note re-sweeps, and every door write is an upsert),
# and the note is the same lap-dedupe head the packet filter reads.
# The mark rides mark-run-hard's verdict-door contract (work#2171): a
# `verdict_settled` refusal — the door judging the run already settled
# (work#2172, in review) — is the benign settled-skip, never a stage
# failure and never a retry-loop.
#
# Routing (GRAPH CONTRACT, byte-for-byte): "Settled, next" re-serves
# the filtered record to the agent pass — the record now carries
# settle_visit (this visit's remaining count); when a FULL cycle
# settles nothing (the count unchanged at the next visit), the stage
# routes the onward labels itself and the loop ends BEFORE the firing
# budget (work#2165: the budget is the safety net, never the exit).
# "Queue settled" and "Batch done, queue not empty" route onward when
# the filter emptied the batch (or a cycle made no progress), re-serving
# nothing (no reader of an empty list); "Queue
# empty" routes the sweep-only lap (the fast path sent a parked-only
# queue — zero packets; the closing pass continues, the reconcile has
# no packets note to read).
#
# The resolve arm (work#2081, the adjudicator self-help follow-up to
# work#2072): the queue-invisible parks — a develop lap that concluded
# blocked(parked)/blocked(soft_stop) while claiming an item — wait for
# a restart or an operator resume; the adjudicator could write the
# verdict but no door made the RUN terminal. The arm walks the CLAIM
# LEDGER (the only surface that names a non-terminal park: the claim it
# pins), and for every claim whose item CLOSED drives the run-resolve
# door (the `run_resolve` grant, [run.grants]): the park settles to the
# terminal verdict its own recorded conclusion named, no worker
# spawned. The GUARD: an OPEN item never resolves (ADR-0057 — a human
# still decides); the door itself refuses every non-park shape (a live
# lap on a closed item is a typed skip, never a write). The
# work#1953 sweep's queue parks drive the same door after their
# merge=refused mark — idempotent on terminal targets.
# The orphaned-park drain arm (work#2212, operator-settled 2026-12-13):
# the parks a SETTLED merge verdict left behind. A finished park whose
# merge verdict is enabled, refused or verified hangs in
# blocked(parked) forever when its claim is gone and its item closed:
# the stale-park sweep needs the plain queue listing, the
# claims-ledger resolve arm needs a live claim, the closing pass
# closes only closable work, and the reconciler releases claims but
# never touches runs (the ~71-run frozen population the item names).
# The arm reads the THREE verdict-filtered merge reads (the settled
# runs left the plain anti-join) and drives the run-resolve door for
# every candidate, ONE call per run. The GUARDS: the finished-park
# shape only (a terminal run answers idempotently — never called), an
# OPEN item never resolves (ADR-0057 — a human still decides; the
# seven hard parks stay), an item-less entry has no signal, and a live
# claim means the machinery still owns the run. The lap's notes dedupe
# (a settled verdict note or a park-resolved note names the run
# before the door is called again) and each resolution records its
# park-resolved note LAST — the lap dedupe and the operator's record.
# Routing is untouched: a drained orphan was never a packet.
# Fact-failure discipline: a failed door read or a missing stdin record
# fails the stage (exit 1, the engine retries); a note without a
# parseable run id settles nothing (fail-open per note).

use ../../../scripts/lib/work_channel.nu [
    server, cli, observation-list-argv, observation-record-argv,
    run-resolve-argv, work-claims-argv, project-claims-argv, work-show-argv,
    read-queue-hard, mark-run-hard, emit-envelope
]

# The finished-park predicate (denkhaus/work#2155's vocabulary): the
# orphan drain arm (work#2212) keeps its door calls tight with the one
# shared predicate — the same shape the closing pass's park-resolve arm
# tests and the queue doors admit.
use ../../../scripts/lib/terminal_status.nu [is-finished-park]

const CALLER = 'adjudicator-settle'
const FIELD = 'merge'
const WORKFLOW = 'develop'

# The lap-transport module (work#2126) owns the cross-lap note grammar:
# the settling/park-resolved head registry, the ULID extraction, and
# the note renderers — this stage reads with `settled-runs` and
# `resolutions` and writes with `verdict-note` / `resolved-note`; no
# local head constant or prose parser remains here.
use ../../../scripts/lib/lap_transport.nu [settled-runs, resolutions, verdict-note, resolved-note]

# The run-resolve door's typed skip codes (work#2081): a refusal
# carrying one of these is the door JUDGING the target — not a park, a
# live engine process, a park with no recorded verdict — never a
# transport failure. The sweep skips those runs; every other failure is
# the stage's (exit 1, the engine retries).
const RESOLVE_SKIP_CODES = ['resolve_not_a_park' 'resolve_engine_running' 'resolve_no_recorded_verdict']

def read-own-notes [own_run: string]: nothing -> list<any> {
    let srv = (server $CALLER)
    let res = (cli $CALLER (observation-list-argv $srv $own_run))
    if $res.exit_code != 0 {
        print -e $"($CALLER): observation list failed for ($own_run): ($res.stderr | str trim | str substring 0..240)"
        exit 1
    }
    let parsed = (try { $res.stdout | from json } catch { null })
    if not ($parsed | describe | str starts-with "record") {
        print -e $"($CALLER): observation list stdout is not the record"
        exit 1
    }
    $parsed | get -o observations | default []
}

# One parked entry's claimed item state through the read door
# (work#1953): 'open' or 'closed'. Null when the entry carries no item
# (or no project) — no signal, the sweep leaves the park alone. HARD on
# transport failure; an item record that does not resolve fails the
# sweep too (the claim names it — a fact failure, never a silent skip).
def read-item-state [project: any, work_item: any]: nothing -> any {
    if ($work_item | is-empty) or ($project | is-empty) { return null }
    let srv = (server $CALLER)
    let res = (cli $CALLER (work-show-argv $srv $project $work_item))
    if $res.exit_code != 0 {
        print -e $"($CALLER): work show failed for ($work_item): ($res.stderr | str trim | str substring 0..240)"
        exit 1
    }
    let parsed = (try { $res.stdout | from json } catch { null })
    if not ($parsed | describe | str starts-with "record") {
        print -e $"($CALLER): work show stdout is not the item record for ($work_item)"
        exit 1
    }
    $parsed | get -o state | default null
}

# The run ids THIS lap's notes already resolved through the door: the
# resolve arm's lap dedupe — the lap-transport reader (work#2126).

# The project's live claims through the ledger door (work#2081): the
# run+item pairs the resolve arm walks — the claim is the only surface
# that names a NON-TERMINAL park (parks are queue-invisible; the claim
# they pin is not). HARD on transport failure: a failed read fails the
# stage (the engine retries).
def read-claims []: nothing -> list<any> {
    read-project-claims 'self'
}

# One EXPLICIT project's live claims through the ledger door
# (work#2212): the orphan drain walks queue entries whose project need
# not be the caller's own — the closing pass's admission pre-check
# walks the same shapes. The parse is this file's one claims home.
def read-project-claims [project: string]: nothing -> list<any> {
    let srv = (server $CALLER)
    let res = (cli $CALLER (project-claims-argv $srv $project))
    if $res.exit_code != 0 {
        print -e $"($CALLER): work claims read failed for ($project): ($res.stderr | str trim | str substring 0..240)"
        exit 1
    }
    let parsed = (try { $res.stdout | from json } catch { null })
    let shape = ($parsed | describe)
    # A JSON array of claim records parses as a list (or a table, nu's
    # name for a list of records) — never a scalar or a record.
    if not (($shape | str starts-with "list") or ($shape | str starts-with "table")) {
        print -e $"($CALLER): work claims stdout is not the claim list"
        exit 1
    }
    $parsed
}

# One run-resolve drive (work#2081): settle the target's resumable park
# to the terminal verdict its own conclusion recorded. The door's typed
# refusals (a live run, a conclusion-less park, a running engine
# process) are the door JUDGING the target — a skip, never a stage
# failure; every other failure is HARD (the engine retries the sweep,
# and the door is idempotent). Returns the resolved run id, null on a
# skip.
def resolve-park [run_id: string]: nothing -> any {
    let srv = (server $CALLER)
    let res = (cli $CALLER (run-resolve-argv $srv $run_id))
    if $res.exit_code != 0 {
        let err = ($res.stderr | str trim)
        # A typed refusal is the door JUDGING the target (a live run, a
        # conclusion-less park, a running engine process) — a skip. A
        # 404 (a claim whose run record is gone, reconciler territory)
        # skips alike: the ledger read names it, the run's own
        # resolution is nothing this sweep can drive. One token list,
        # case-folded — no boolean operators (nu 0.117 deprecates them
        # in expression position).
        let skip_tokens = ($RESOLVE_SKIP_CODES | append 'not found')
        let skippable = ($skip_tokens | any {|token| ($err | str lowercase | str contains $token)})
        if $skippable {
            return null
        }
        print -e $"($CALLER): run resolve failed for ($run_id): ($err | str substring 0..240)"
        exit 1
    }
    let parsed = (try { $res.stdout | from json } catch { null })
    if not ($parsed | describe | str starts-with "record") {
        print -e $"($CALLER): run resolve stdout is not the resolve record for ($run_id)"
        exit 1
    }
    if ($parsed | get -o park_settled | default false) {
        $run_id
    } else {
        null
    }
}

# The resolve arm (work#2081): every live claim whose item CLOSED names
# a settled park candidate — the operator's close IS the answer, the
# same condition the stale-park sweep judges. The GUARD: an OPEN item
# never resolves (the question may be live, ADR-0057 — a human still
# decides); the door itself refuses every non-park shape, so an active
# lap or an ordinary terminal run on a closed item is a typed skip, not
# a write. Returns the resolved run ids (the operator's note lands per
# resolution — plain concatenation, retry-safe: the door is idempotent
# and the note is the lap dedupe).
def resolve-settled-parks [resolved: list<string>]: nothing -> list<string> {
    mut resolved_now = []
    for claim in (read-claims) {
        let run_id = ($claim | get -o runId | default '')
        let item = ($claim | get -o itemKey | default '')
        if ($run_id | is-empty) or ($item | is-empty) { continue }
        if ($run_id in $resolved) or ($run_id in $resolved_now) { continue }
        let state = (read-item-state 'self' $item)
        if $state != 'closed' { continue }
        let done = (resolve-park $run_id)
        if $done == null { continue }
        let note = ((resolved-note $run_id ('the claimed item ' + $item + ' is closed; the park settled to its recorded terminal verdict (work#2081)')).text)
        let srv = (server $CALLER)
        let res = (cli $CALLER (observation-record-argv $srv 'note' $note))
        if $res.exit_code != 0 {
            print -e $"($CALLER): resolution note failed for ($run_id): ($res.stderr | str trim | str substring 0..240)"
            exit 1
        }
        print ($CALLER + ': resolved park ' + $run_id + ' — item ' + $item + ' closed')
        $resolved_now = ($resolved_now | append $run_id)
    }
    $resolved_now
}

# The orphaned-park drain arm (work#2212): every finished park the
# THREE verdict-filtered merge reads name — a settled verdict's park —
# with the context-dependent decision per run (see the header). The
# door invocation mirrors the resolve arm's (work#2081) and the
# closing pass's park-resolve arm (work#2155): one run-resolve call,
# the typed refusals the door JUDGING the target — a skip, never a
# stage failure. Returns the drained run ids. The lap's notes
# (`settled`, `resolved`) and this visit's own resolutions
# (`resolved_now`) dedupe before the door: one call per run.
def drain-orphaned-parks [
    settled: list<string>,
    resolved: list<string>,
    resolved_now: list<string>
]: nothing -> list<string> {
    mut drained = []
    mut claims_cache = {}
    for verdict in ['enabled' 'refused' 'verified'] {
        for entry in (read-queue-hard $CALLER 'merge' 'develop' $verdict) {
            let run_id = ($entry | get -o run | default {} | get -o id | default '')
            if ($run_id | is-empty) { continue }
            if ($run_id in $settled) or ($run_id in $resolved) or ($run_id in $resolved_now) or ($run_id in $drained) { continue }
            # The finished-park shape only (work#2155's vocabulary, the
            # predicate the queue doors admit by): a terminal run
            # answers idempotently — never called; the non-park shapes
            # never list here anyway, the check keeps the door call
            # tight.
            let lifecycle = ($entry | get -o run | default {} | get -o lifecycle | default {} | get -o status | default {})
            if not (is-finished-park ($lifecycle | get -o kind | default '') ($lifecycle | get -o blocked_reason | default null)) { continue }
            let work_item = ($entry | get -o work_item | default null)
            let project = ($entry | get -o project | default null)
            if ($work_item | is-empty) or ($project | is-empty) { continue }
            # THE GUARD: an OPEN item never resolves (ADR-0057 — a
            # human still decides; the hard parks stay). The close
            # disposition IS the answer: the door's closed state covers
            # both close senses (landed and refused), no signal stays
            # untouched.
            let state = (read-item-state $project $work_item)
            if $state != 'closed' { continue }
            # No live claim: the run the machinery no longer holds is
            # the orphan — a live claim means the closing pass or the
            # reconciler still owns it.
            if (($claims_cache | get -o $project) == null) {
                $claims_cache = ($claims_cache | insert $project (read-project-claims $project))
            }
            let live = ($claims_cache | get $project)
            if ($live | any {|c| ($c | get -o runId | default '') == $run_id}) { continue }
            let done = (resolve-park $run_id)
            if $done == null { continue }
            # The park-resolved note — the lap dedupe (the `resolutions`
            # reader) AND the operator's record — recorded LAST
            # (retry-safe, the same order the other arms use).
            let note = ((resolved-note $run_id ('the orphaned park drains — the merge verdict is settled, the item ' + $work_item + ' is closed, no claim holds (work#2212)')).text)
            let srv = (server $CALLER)
            let res = (cli $CALLER (observation-record-argv $srv 'note' $note))
            if $res.exit_code != 0 {
                print -e $"($CALLER): resolution note failed for ($run_id): ($res.stderr | str trim | str substring 0..240)"
                exit 1
            }
            print ($CALLER + ': drained orphaned park ' + $run_id + ' — item ' + $work_item + ' closed, no claim (work#2212)')
            $drained = ($drained | append $run_id)
        }
    }
    $drained
}

# The stale-park sweep (work#1953): every parked entry the record's
# sweep surface names, with the context-dependent decision per run (see
# the header). Returns the swept run ids — the packet filter drops
# them beside the lap's notes. Idempotent per lap: the verdict note
# each settlement records is the dedupe (a run in `settled` never
# re-sweeps), and it lands LAST — a retry before the note re-sweeps
# over door writes that all upsert.
def sweep-parks [parked_sweep: list<any>, settled: list<string>]: nothing -> list<string> {
    mut swept = []
    for entry in $parked_sweep {
        let run_id = ($entry | get -o run_id | default '')
        let work_item = ($entry | get -o work_item | default null)
        if ($run_id | is-empty) or ($run_id in $settled) or ($run_id in $swept) { continue }
        let state = (read-item-state ($entry | get -o project | default null) $work_item)
        if $state != 'closed' { continue }
        # The automatic unpark/unblock: the refused verdict settles the
        # run (it leaves the merge queue) and releases the claim (the
        # reconciler's refused arm) — the item's close disposition IS
        # the answer, no manual disposition. The mark rides
        # mark-run-hard: a `verdict_settled` refusal (the verdict door,
        # work#2172) is the benign settled-skip — the door's answer is
        # the authority, never a retry-loop (work#2171). When the door
        # refused the write the run was ALREADY settled by another
        # writer's verdict: the sweep records NO settlement note (the
        # note's merge=refused story would be false — the other verdict
        # is the record) and the run still joins the swept list (it left
        # the queue; its packet drops; the fresh-verdict filter agrees).
        let wrote = (mark-run-hard $CALLER 'merge' $run_id 'refused')
        # The run resolves too (work#2081): the sweep does not stop at
        # the verdict — a target that still stands in a park settles to
        # its recorded terminal verdict through the door. A terminal
        # target (the queue's parks) answers idempotently; a typed
        # refusal is the door judging the shape — a skip, never a stage
        # failure.
        let _ = (resolve-park $run_id)
        if not $wrote {
            print ($CALLER + ': skipped settled park ' + $run_id + ' — the door refused the write, the verdict on record is the answer (work#2171)')
            $swept = ($swept | append $run_id)
            continue
        }
        # The settlement note — the lap dedupe AND the operator's
        # record — recorded LAST (retry-safe, see the header). Plain
        # concatenation: the note carries item keys and prose tails.
        # work#2171: one wording for every shape — the no_filing triage
        # arm and its already-landed split retired with the grant; the
        # records ride the triager (ADR-0044).
        let why = ('the claimed item ' + $work_item + ' is closed — merge=refused; the records ride the triager (work#1953)')
        let note = ((verdict-note $run_id 'merge' 'refused' $why).text)
        let srv = (server $CALLER)
        let res = (cli $CALLER (observation-record-argv $srv 'note' $note))
        if $res.exit_code != 0 {
            print -e $"($CALLER): settlement note failed for ($run_id): ($res.stderr | str trim | str substring 0..240)"
            exit 1
        }
        print ($CALLER + ': swept park ' + $run_id + ' — item ' + $work_item + ' closed')
        $swept = ($swept | append $run_id)
    }
    $swept
}

def main [--smoke]: nothing -> nothing {
    let own_run = ($env.FABRO_RUN_ID? | default '')
    if ($own_run | is-empty) {
        print -e $"($CALLER): FABRO_RUN_ID is not bound — the stage reads its own lap's notes"
        exit 1
    }
    let raw = (cat | str join | str trim)
    if ($raw | is-empty) {
        print -e $"($CALLER): stdin carried no adjudication record — the engine's stdin_source must feed output.adjudication"
        exit 1
    }
    let record = (try { $raw | from json } catch { null })
    if not ($record | describe | str starts-with "record") {
        print -e $"($CALLER): stdin is not the adjudication record: ($raw | str substring 0..120)"
        exit 1
    }
    let observations = (read-own-notes $own_run)
    let settled = (settled-runs $observations)
    # The stale-park sweep first (work#1953): its settlements drop
    # packets beside the lap's own notes.
    let swept = (sweep-parks ($record | get -o parked_sweep | default []) $settled)
    # The resolve arm (work#2081): the claims-ledger walk that reaches
    # the queue-invisible parks — a settled park (item closed) resolves
    # to its recorded terminal verdict without restart or operator
    # action. Routing is untouched: a resolved park was never a packet.
    let resolved_notes = (resolutions $observations)
    let resolved_now = (resolve-settled-parks $resolved_notes)
    if ($resolved_now | is-not-empty) {
        print $"($CALLER): resolved \(($resolved_now | length)\) settled park\(s\) \(work#2081\)"
    }
    # The orphaned-park drain (work#2212): the settled-verdict parks the
    # other arms cannot see — the verdict-filtered reads walk them, one
    # resolve call per run, the lap's notes dedupe. Routing is
    # untouched: a drained orphan was never a packet.
    let drained = (drain-orphaned-parks $settled $resolved_notes $resolved_now)
    if ($drained | is-not-empty) {
        print $"($CALLER): drained \(($drained | length)\) orphaned park\(s\) \(work#2212\)"
    }
    let packets = ($record | get -o packets | default [])
    let had_packets = (not ($packets | is-empty))
    # The fresh-verdict filter (work#2165): the queue door is the
    # deterministic truth about which packets are still unsettled. The
    # note filter above fails open per drifted note — the live lap of
    # 2026-12-12 burned ELEVEN verdict notes on ONE run the pass had
    # already settled, including a flip to merge=refused after the
    # item had closed. A run the pass settled leaves the merge queue
    # the moment its mark lands (the queue lists pending and parked
    # only), so a packet whose run no longer lists — settled
    # enabled/refused/verified, or the run gone — drops HERE, note or
    # no note. A parked run still lists and re-serves: its parked-fork
    # note is this stage's drop for that class, and the 2026-12-03
    # re-park guard stays note-based (parked is not settled).
    let fresh = (read-queue-hard $CALLER $FIELD $WORKFLOW)
    let fresh_ids = ($fresh | each {|e| $e | get -o run | default {} | get -o id | default '' })
    let drop = ($settled | append $swept)
    let remaining = ($packets | where {|p|
        let rid = ($p | get -o run_id | default '')
        (($rid not-in $drop) and ($rid in $fresh_ids))
    })
    if ($remaining | is-empty) {
        # The batch is fully settled: route onward, re-serve nothing —
        # no reader of an empty list. The sweep-only lap (the fast path
        # routed a parked-only queue here, zero packets at entry) routes
        # "Queue empty": the closing pass continues, and the reconcile —
        # whose worklist is the packets note the fast path records only
        # when packets exist — has nothing to read.
        let label = (if not $had_packets {
            "Queue empty"
        } else if (($record | get -o remaining_in_queue | default 0) > 0) {
            "Batch done, queue not empty"
        } else {
            "Queue settled"
        })
        {preferred_next_label: $label} | to json --raw | print
        return
    }
    # The no-progress exit (work#2165, the failed lap of 2026-12-12:
    # node 4 burned its firing budget of 30 re-adjudicating packets the
    # pass had already settled). The re-served record carries
    # settle_visit — this visit's remaining count; when a FULL cycle
    # (one agent firing + this filter) settles nothing — the count is
    # unchanged — the loop ends HERE, on the onward labels, and the
    # remainder waits for the next lap. The loop's normal exit is the
    # consumed packet list (this guard + the fresh-verdict filter
    # above); max_visits stays the safety net, never the exit.
    let prior = ($record | get -o settle_visit | default {})
    let prior_remaining = ($prior | get -o remaining | default (-1))
    if ($prior_remaining == ($remaining | length)) {
        let label = (if (($record | get -o remaining_in_queue | default 0) > 0) {
            "Batch done, queue not empty"
        } else {
            "Queue settled"
        })
        print $"($CALLER): a full cycle settled nothing \(($remaining | length) packet\(s\) remain\) — the loop ends early, the remainder waits for the next lap \(work#2165\)"
        {preferred_next_label: $label} | to json --raw | print
        return
    }
    let updated = ($record | reject packets | upsert settle_visit {
        visits: (($prior | get -o visits | default 0) + 1),
        remaining: ($remaining | length),
    } | insert packets $remaining)
    emit-envelope 'Settled, next' 'adjudication' $updated $smoke
}
