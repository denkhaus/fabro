#!/usr/bin/env nu
# The adjudicator closing pass (ADR-0039 stage E, denkhaus/work#1107):
# the LLM-free second half of pass two. Two verdict-flipped queue reads
# are the worklist; every entry whose run claimed a work item CLOSES it
# — the claim lands through the door (the adjudicator is the only
# closer, decision 6):
#
#   - `closable = enabled` (the merger's settled verdict): the run
#     merged — the close is merge-complete;
#   - `merge = verified` (work#1968, decision 6's second arm): the
#     agent pass's blocked review verified the run's park as already
#     landed or stale. work#2176 (ADR-0061 decision 5): the verdict
#     write is the dispose stage's (the agent proposes, dispose marks),
#     so this sweep is the close's primary path — the agent can no
#     longer vouch and close in one breath. A close the radius or the
#     proof guard deferred, or one a failed lap never reached, retries
#     here every lap as before.
#
# A verified run whose item is already closed answers
# [close_no_live_claim]: done, like every other settled entry.
#
# IDEMPOTENCE IS THE DOOR'S OWN ERROR CODES (gap-safe, no prose
# matching — fabro #1118): the door's refusals carry stable codes the
# CLI renders as ` [code]` at the detail's end; the pass matches the
# code, never the prose:
#   - [close_no_live_claim] -> already closed (a previous pass or the
#                              user); done, not a failure.
#   - [close_radius_open]   -> the radius holds open items; the close
#                              waits, the next pass retries.
#   - 200                   -> landed; the item earned its close.
#
# FAILURE ISOLATION (denkhaus/work#2122, the starvation family): the
# door's EXPECTED refusal [close_not_closable] — the item's claim run
# carries neither closable: enabled nor a close-authorized
# merge: verified — DEFERS the entry instead of failing the stage. A
# worklist entry can be verdict-less at the door even though the queue
# admitted it: the queue decorates the entry off the run's LATEST
# claim, while the door authorizes off the item's ACTIVE claim (a
# re-claimed item: an earlier lap's run carries closable=enabled, the
# newer lap's run — verdict-none, PR open — holds the live claim), and
# the verified arm's provenance (a writer that does not vouch) is only
# checkable at the door. One refused close must never fail the stage
# and starve every closable-enabled close behind it; the entry defers,
# the sweep continues, the next pass retries. The stage fails only on
# door-infrastructure errors — an unknown refusal, a transport or
# parse failure — never on an expected refusal. Ordering (fix
# direction c) needs no change: the sweep walks the whole worklist
# page in one pass, so no entry can mask another once the stage stops
# dying.
#
# ADMISSION PRE-CHECK (denkhaus/work#2144): before any guard or close
# attempt, the pass reads the project's LIVE claims (one batched read
# per project) and admits the entry only when the item's live claim
# run carries a satisfying verdict — the same live state the door
# authorizes off, so the check never answers from the stale worklist
# snapshot (the entry-vs-claim drift the #2122 comment names). A
# claim-less item answers already-closed without the attempt; a live
# claim on a verdict-less run defers without the attempt (no close
# call, no `updated` bump — the churn the door's own refusal would
# produce every pass). The verified writer's provenance stays the
# door's own refusal: a vouch-less merge: verified verdict still
# reaches the door and defers through the #2122 backstop.
#
# THE PARK RESOLVE ARM (denkhaus/work#2155): the merge = verified
# worklist also lists the finished parks — blocked runs the queue now
# admits. A verified park whose item is closed has nothing left to
# hold: the close landed the claim, and the run leaves the blocked
# column through the run-resolve door (the `run_resolve` grant,
# work#2081) — without it the run would stand parked on the board
# forever, outside every queue (the settled verdict freed it) and
# outside the settle stage's claims-ledger walk (the close landed the
# claim). The resolve runs ONLY once the item is closed (the open-item
# guard, ADR-0057 semantics); the door's typed refusals (no recorded
# conclusion) are a skip, never a stage failure.
#
# Any OTHER non-zero exit fails the stage (the standing fact-failure
# discipline: never absorb a failed write).
#
# THE RADIUS PRE-CHECK IS THE DEFERRAL (work#1450): before every close
# attempt the pass reads the item's closure radius through the ADR-0038
# read door and SKIPS the attempt while it holds open items — the
# tracker radius IS the deferral state, so a radius-blocked close stops
# churning every pass (no attempt, no `updated` bump). The
# [close_radius_open] refusal arm stays as the race fallback: the read
# and the door check are not one transaction.
#
# THE CLOSES-WHEN PROOF GUARD (denkhaus/work#2022, the work#1538
# incident): a merged pull request is never the closes-when when the
# clause names a proof OUTSIDE the pull request — a full bench pass, a
# deploy window, a live proof. Before every close attempt the pass
# reads the claimed item's body; a Closes-when clause naming such a
# proof DEFERS the close until the proof is recorded on the item (an
# item comment carrying the proof's token — the fabro-test PR record,
# the deploy window's evidence). The deferral runs BEFORE the radius
# pre-check and NAMES the outstanding clause (the envelope's
# proof_pending list): the item stays open after the merge, exactly the
# demand's shape — the closing pass names the outstanding proof instead
# of closing. A recorded proof passes the guard; the close proceeds to
# the radius pre-check as before. Read policy is the radius arm's own:
# the body and comments reads are HARD (a failed read fails the stage —
# the guard never silently reads as "no proof").

use ../../../scripts/lib/work_channel.nu [server, work-close-argv, work-radius-argv, work-show-argv, work-comments-argv, project-claims-argv, run-resolve-argv, cli, read-queue-hard, emit-envelope]
use ../../../scripts/lib/terminal_status.nu [is-finished-park]

const CALLER = 'adjudicator-closing-pass'
const FIELD = 'closable'
const VERDICT = 'enabled'
const WORKFLOW = 'develop'

# The external-proof markers (work#2022): Closes-when tokens whose
# presence names a proof OUTSIDE the pull request — a full bench or
# workbench pass, a deploy window or deployment, a live proof or live
# run. A merged PR is never that proof, so a clause carrying one of
# these tokens defers the close until the item records the proof. The
# list is narrow on purpose: bare 'live' (an ordinary adjective) never
# matches; only the compound live-proof/live-run shapes do.
const PROOF_TOKENS = ['bench pass' 'workbench' 'bench' 'deploy window' 'deployment' 'deploy' 'live proof' 'live run']

# The run-resolve door's typed skip codes (work#2081, the settle
# stage's list): the door JUDGING the target, never a transport
# failure.
const RESOLVE_SKIP_CODES = ['resolve_not_a_park' 'resolve_engine_running' 'resolve_no_recorded_verdict']

# Whether a queue entry's run is a finished park (denkhaus/work#2155):
# a blocked run on a concluded worker — the shape the resolve arm
# settles once its item closed.
def finished-park-entry [entry: any]: nothing -> bool {
    let status = ($entry.run | get -o lifecycle | default {} | get -o status | default {})
    is-finished-park ($status | get -o kind | default '') ($status | get -o blocked_reason | default null)
}

# One run-resolve drive for a closed-item park (denkhaus/work#2155):
# returns the run id when the door settled the park, null on the
# door's typed refusal. HARD on every other failure (the engine retries
# the sweep; the door is idempotent on a terminal target).
def resolve-closed-park [srv: string, run_id: string]: nothing -> any {
    let res = (cli $CALLER (run-resolve-argv $srv $run_id))
    if $res.exit_code != 0 {
        let err = ($res.stderr | str trim)
        let skippable = ($RESOLVE_SKIP_CODES | any {|token| ($err | str lowercase | str contains $token) })
        if $skippable { return null }
        print -e $"($CALLER): run resolve failed for ($run_id): ($err | str substring 0..240)"
        exit 1
    }
    $run_id
}

# Pure (work#2022): the lines of the body's `Closes when` section —
# from the heading that names it to the next heading (or the end). A
# body without the heading answers [].
def closes-when-section [body: string]: nothing -> list<string> {
    mut in_section = false
    mut kept = []
    for line in ($body | lines) {
        let trimmed = ($line | str trim)
        let low = ($trimmed | str lowercase)
        if ($low | str starts-with '#') {
            if ($low | str contains 'closes') and ($low | str contains 'when') {
                $in_section = true
                continue
            }
            if $in_section { break }
            continue
        }
        if $in_section { $kept = ($kept | append $trimmed) }
    }
    $kept
}

# Pure (work#2022): the FIRST Closes-when clause naming a proof outside
# the pull request — {token, clause} (the token is the first PROOF_TOKEN
# hit in const order, the clause the trimmed line), null when every
# clause is PR-internal or the section is absent.
export def closes-when-external-proof [body: string]: nothing -> any {
    let matches = (closes-when-section $body | each {|line|
        let low = ($line | str lowercase)
        let hits = ($PROOF_TOKENS | where {|t| ($low | str contains $t)})
        if ($hits | is-empty) { null } else { {token: ($hits | first), clause: $line} }
    } | where {|m| $m != null})
    if ($matches | is-empty) { null } else { $matches | first }
}

# Pure (work#2022): whether the item's comments record the clause's
# outstanding proof — any comment body carrying the proof's token (the
# fabro-test PR record, the deploy window's evidence) counts; the
# answer channel is the record, the token is the join.
export def proof-on-record? [token: string, comments: list<any>]: nothing -> bool {
    let low = ($token | str lowercase)
    $comments | any {|c| (($c | get -o body | default '') | str lowercase | str contains $low)}
}

# The item body read (work#2022): HARD on transport AND parse failure —
# the closes-when guard feeds the deferral decision, and a silent empty
# body would close items whose proof never landed (the exact work#1538
# incident this guard exists for).
def read-item-body-hard [srv: string, project: string, work_item: string]: nothing -> string {
    let res = (cli $CALLER (work-show-argv $srv $project $work_item))
    if $res.exit_code != 0 {
        print -e $"($CALLER): work show failed for ($work_item): ($res.stderr | str trim | str substring 0..240)"
        exit 1
    }
    let parsed = (try { $res.stdout | from json } catch { null })
    if ($parsed | describe | str starts-with "record") {
        $parsed | get -o body | default ''
    } else {
        print -e $"($CALLER): work show returned no item record for ($work_item) — the closes-when guard cannot read blind"
        exit 1
    }
}

# The item comments read (work#2022): the proof record channel, read
# only when a clause names an external proof. HARD — same policy as the
# body read (a failed read never reads as "no proof on record").
def read-comments-hard [srv: string, project: string, work_item: string]: nothing -> list<any> {
    let res = (cli $CALLER (work-comments-argv $srv $project $work_item))
    if $res.exit_code != 0 {
        print -e $"($CALLER): work comments failed for ($work_item): ($res.stderr | str trim | str substring 0..240)"
        exit 1
    }
    let parsed = (try { $res.stdout | from json } catch { null })
    if ($parsed | describe | str starts-with "record") {
        $parsed | get -o comments | default []
    } else {
        print -e $"($CALLER): work comments returned no record for ($work_item) — the proof channel cannot read blind"
        exit 1
    }
}

# The radius pre-check read (work#1450): the OPEN work items linked to
# the item's observations — the tracker's own deferral state for the
# close. HARD on transport AND parse failure: the read feeds the skip
# decision, and a parse failure silently read as "no radius" would
# revert the guard to per-pass churn (the deliberate deviation from the
# fast-path's read-radius, whose [] parse arm fits its park arm; #1132
# keeps each pass's failure policy beside the pass).
def read-radius-hard [srv: string, project: string, work_item: string]: nothing -> list<any> {
    let res = (cli $CALLER (work-radius-argv $srv $project $work_item))
    if $res.exit_code != 0 {
        print -e $"($CALLER): work radius failed for ($work_item): ($res.stderr | str trim | str substring 0..240)"
        exit 1
    }
    let parsed = (try { $res.stdout | from json } catch { null })
    if ($parsed | describe | str starts-with "record") {
        $parsed | get -o radius | default []
    } else {
        print -e $"($CALLER): work radius returned no record for ($work_item) — a silent empty would revert the guard to churn"
        exit 1
    }
}

# The live-claims read (work#2144): the project's live claim rows — the
# admission pre-check's basis. HARD on transport AND parse failure: the
# read feeds the admission decision, and a silent empty list would
# classify every entry as already-closed (the exact anti-work shape).
def read-claims-hard [srv: string, project: string]: nothing -> list<any> {
    let res = (cli $CALLER (project-claims-argv $srv $project))
    if $res.exit_code != 0 {
        print -e $"($CALLER): work claims failed for project ($project): ($res.stderr | str trim | str substring 0..240)"
        exit 1
    }
    let parsed = (try { $res.stdout | from json } catch { null })
    # The shape guard: `from json` turns a JSON array of same-shaped
    # objects into a nushell TABLE (heterogeneous or empty arrays stay a
    # list), so both spellings are the one valid answer — anything else
    # (a record envelope, plain text) is not the claims read.
    let shape = ($parsed | describe)
    if ($shape | str starts-with "list") or ($shape | str starts-with "table") {
        $parsed
    } else {
        print -e $"($CALLER): work claims returned no list for project ($project) — the admission pre-check cannot read blind"
        exit 1
    }
}

def main [--smoke]: nothing -> nothing {
    let srv = (server $CALLER)
    let merged = (read-queue-hard $CALLER $FIELD $WORKFLOW $VERDICT)
    let verified = (read-queue-hard $CALLER 'merge' $WORKFLOW 'verified')
    let entries = ($merged | append $verified)
    # Only entries with BOTH decoration halves can close: the work item
    # names the target, the project scopes the close (work#1113 — the
    # project rides the entry, never a hardcode).
    let closable = ($entries | where {|e|
        ($e | get -o work_item | default '') != '' and ($e | get -o project | default '') != ''
    })
    print $"($CALLER): \(($closable | length)\) of them carry a claimable work item"

    # work#2144: the runs whose verdicts can satisfy the door — the
    # union of both worklists' run ids. The door authorizes a close
    # exactly when the item's LIVE claim run is among them (plus the
    # verified writer's vouch, which only the door can check — the
    # refusal backstop below stays for that class).
    let verdict_runs = ($closable | each {|e| $e.run.id})
    # work#2144: the live-claims cache, one batched read per project —
    # the entry list can span projects, and the claims door is
    # project-scoped.
    mut claims_cache = {}

    mut landed = []
    mut radius_deferred = []
    mut open_radius = []
    mut already_closed = []
    mut proof_pending = []
    mut verdict_pending = []
    mut resolved_parks = []
    for entry in $closable {
        let run_id = $entry.run.id
        let work_item = $entry.work_item
        let project = $entry.project
        if ($claims_cache | get -o $project) == null {
            $claims_cache = ($claims_cache | insert $project (read-claims-hard $srv $project))
        }
        let claims = ($claims_cache | get $project)
        # work#2144: the admission pre-check — the LIVE claim decides
        # whether the door can authorize this entry at all, so a
        # provably-futile attempt never happens (no close call, no
        # `updated` bump, no churn). The worklist snapshot is run-scoped
        # and can be stale (the entry-vs-claim drift: an earlier lap's
        # run carries the verdict, a newer lap's run holds the claim);
        # the claims read is the live state the door itself authorizes
        # off, so the check is sound against exactly what the door will
        # see — modulo the verified writer's provenance, which stays
        # the door's own refusal.
        let live = ($claims | where {|c| ($c | get -o itemKey | default '') == $work_item})
        if ($live | is-empty) {
            # No live claim: the door would answer [close_no_live_claim]
            # — the item is already closed (a previous pass or the
            # user). Name it without the attempt.
            $already_closed = ($already_closed | append $work_item)
            # work#2155: a verified park whose item is already closed
            # has nothing left to hold — the run leaves the blocked
            # column.
            if (finished-park-entry $entry) {
                let done = (resolve-closed-park $srv $run_id)
                if $done != null { $resolved_parks = ($resolved_parks | append $run_id) }
            }
            continue
        }
        let live_run = (($live | first) | get -o runId | default '')
        if ($live_run not-in $verdict_runs) {
            # The item's live claim run carries no satisfying verdict —
            # the re-claimed shape (work#2122): the door would refuse
            # [close_not_closable]. Defer without the attempt; the next
            # pass re-checks against the live claim.
            $verdict_pending = ($verdict_pending | append $work_item)
            print ($CALLER + ': verdict pending for ' + $work_item + ' — the live claim run carries no satisfying verdict, the entry defers before the door (work#2144)')
            continue
        }
        # work#2022: the closes-when proof guard runs BEFORE the radius
        # pre-check — a proof outside the pull request (a full bench
        # pass, a deploy window, a live proof) defers the close until
        # the item records it, and the outstanding clause is NAMED (the
        # envelope's proof_pending list) even when a radius would also
        # defer. No close attempt, no churn — same shape as the radius
        # deferral below.
        let body = (read-item-body-hard $srv $project $work_item)
        let proof = (closes-when-external-proof $body)
        if $proof != null {
            let comments = (read-comments-hard $srv $project $work_item)
            if not (proof-on-record? $proof.token $comments) {
                $proof_pending = ($proof_pending | append {item: $work_item, proof: $proof.clause})
                print ($CALLER + ': proof pending for ' + $work_item + ' — the outstanding closes-when clause: ' + $proof.clause)
                continue
            }
        }
        # The pre-check: defer while the radius holds open items — no
        # close attempt, no churn; the door's own refusal would bump
        # `updated` every pass (work#1418's live specimen).
        let rad = (read-radius-hard $srv $project $work_item)
        if not ($rad | is-empty) {
            $radius_deferred = ($radius_deferred | append $work_item)
            continue
        }
        let reason = (if ($entry.verdict? | default '') == 'verified' {
            $"verified by the adjudicator \(run ($run_id) merge=verified, work#1968\)"
        } else {
            $"landed via merger \(run ($run_id) closable=enabled\)"
        })
        let res = (cli $CALLER (work-close-argv $srv $project $work_item $reason))
        let stderr = ($res.stderr | str trim)
        if $res.exit_code == 0 {
            $landed = ($landed | append $work_item)
            print $"($CALLER): landed ($work_item) \(run ($run_id)\)"
            # work#2155: the close landed the claim — a finished park
            # resolves off the blocked column in the same sweep.
            if (finished-park-entry $entry) {
                let done = (resolve-closed-park $srv $run_id)
                if $done != null {
                    $resolved_parks = ($resolved_parks | append $run_id)
                    print $"($CALLER): resolved park \(run ($run_id)\) — item ($work_item) closed"
                }
            }
        } else if ($stderr | str contains '[close_no_live_claim]') {
            $already_closed = ($already_closed | append $work_item)
            if (finished-park-entry $entry) {
                let done = (resolve-closed-park $srv $run_id)
                if $done != null { $resolved_parks = ($resolved_parks | append $run_id) }
            }
        } else if ($stderr | str contains '[close_radius_open]') {
            $open_radius = ($open_radius | append $work_item)
        } else if ($stderr | str contains '[close_not_closable]') {
            # work#2122: the door's expected refusal — the item's claim
            # run carries neither closable: enabled nor a vouching
            # merge: verified (the re-claimed-item shape, or a verified
            # verdict whose writer does not vouch). The entry DEFERS
            # and the sweep continues: one refused close never fails
            # the stage, never starves the closes behind it.
            $verdict_pending = ($verdict_pending | append $work_item)
            print ($CALLER + ': verdict pending for ' + $work_item + ' — the door refuses the close, the entry defers (work#2122)')
        } else {
            print -e $"($CALLER): work close failed for ($work_item): ($stderr | str substring 0..300)"
            exit 1
        }
    }

    print $"($CALLER): landed \(($landed | length)\), verdict-deferred \(($verdict_pending | length)\) \(work#2122\), proof-deferred \(($proof_pending | length)\) \(work#2022\), radius-deferred \(($radius_deferred | length)\), radius-open \(($open_radius | length)\) \(race fallback\), already-closed \(($already_closed | length)\), parks resolved \(($resolved_parks | length)\) \(work#2155\)"
    let closing = {
        landed: $landed,
        # work#2122: the entries the door refused for an unsettled
        # verdict — named, retried by the next pass.
        verdict_pending: $verdict_pending,
        # work#2022: the outstanding closes-when proofs, named — one
        # {item, proof} record per deferred close.
        proof_pending: $proof_pending,
        radius_deferred: $radius_deferred,
        radius_open: $open_radius,
        already_closed: $already_closed,
        # work#2155: the finished parks the sweep resolved off the
        # blocked column — their item closed, the run terminal.
        resolved_parks: $resolved_parks,
    }
    emit-envelope 'Closing pass done' 'closing' $closing $smoke
}
