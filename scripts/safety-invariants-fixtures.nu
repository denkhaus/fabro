#!/usr/bin/env nu
# safety-invariants-fixtures (denkhaus/work#2056): the safety-table
# invariant lane — the line's delete/reap/claim invariants asserted as
# properties over SEEDED BOARD-SHAPE FIXTURES, the compositions the
# per-unit fixtures never built (resumed parks, quota windows,
# trunk-move checkout windows, mixed parked/running boards).
#
# Born from the 2026-12-07 finding: three composition-class bugs in one
# day (work#2041, work#2043, work#2055) — the units were correct per
# their specs and the SPECS were incomplete. The cure shape is the
# work#1773 lane pattern: an automated lane asserting a system-wide
# invariant, not per-unit tests.
#
# Class-to-test map (invariant -> historical incident):
#   1. deletion safety — deletable implies no open current_work_item,
#      no live claim, no open PR, no untriaged triageable observations
#      -> work#2055 (succeeded runs with OPEN items read deletable).
#      Rust teeth: the exhaustive property in
#      lib/apps/fabro-server/src/server/deletion_safety_invariant_tests.rs.
#   2. claim lifecycle — every granted/active claim resolves to a live
#      run; no live claim outlives a terminal completion (the resumed
#      shape) -> work#2055's second gap, the partial release.
#   3. reap protection — a sandbox-reap candidate is terminal
#      Succeeded/Failed/Dead and past the floor; HumanNeeded, resumable
#      parks and preserve runs are NEVER candidates -> work#168's
#      protection set (brake widens the age window, never the set).
#   4. park disposition — every parked/blocked run carries a
#      claim/item association or an explicit park reason -> the
#      work#2041/work#2043 composition class (trunk-move checkout
#      windows, /tmp checkout bursts on the */10 cadence).
#
# The regression-proof arm replicates the work#2055 PRE-FIX evaluator
# (the blocker set minus the current-item check) over the incident
# board: it reads deletable=true while the invariant REDS — the
# recorded proof that the invariant test fails on the pre-fix
# evaluator. The post-fix replica blocks, and the invariant holds.
#
# Teeth beyond the fixtures: presence pins (the window-gate-smoke
# pattern) hold the lane's Rust teeth and its wiring in place — the
# exhaustive deletion-safety property, the OpenCurrentWorkItem code,
# the reap candidate filter, and this battery's registration in
# battery-runner.nu + verify.nu. A silent deletion REDs here.
#
# Runs on every gate: battery-runner `all` (the qualitygate's
# check-loop-assets tier, BOTH main paths — crates touched or not) and
# the verify.nu implementer stage's unconditional safety-invariants
# lane. Pure nu, no cargo, no server.
#
# Usage: nu scripts/safety-invariants-fixtures.nu  (exit 0 = all green)

const ROOT = (path self | path dirname | path dirname)

def fail [what: string]: nothing -> nothing {
    print -e ('safety-invariants-fixtures: RED — ' + $what)
    exit 1
}

def pass [case: string]: nothing -> nothing {
    print ('safety-invariants-fixtures: PASS ' + $case)
}

# ── Board-shape fixture vocabulary ──────────────────────────────────────
# One run row of a board. Fields:
#   id, status — 'running' | 'human_needed' | 'parked' | 'succeeded' |
#     'failed' | 'dead'
#   item_state — the current_work_item resolution: 'open' | 'closed' | null
#   claim_state — 'granted' | 'active' | 'released' | null
#   pr — 'none' | 'unknown' | 'open' | 'merged' | 'closed'
#   triage — the run's observation record states
#   open_linked / in_progress_linked — linked-item counts
#   branch_published — a branch went out
#   park_reason — explicit park disposition, null when none
#   preserve — the lifecycle.preserve flag
#   completed_hours_ago — terminal transition age, null when not terminal
#   retained — the sandbox-reap cursor; false = already reaped

def run-row [
    id: string
    status: string
    --item-state: string = ''
    --claim-state: string = ''
    --pr: string = 'none'
    --triage: list<string> = []
    --open-linked: int = 0
    --in-progress-linked: int = 0
    --branch-published
    --park-reason: string = ''
    --preserve
    --completed-hours-ago: int = -1
    --retained: int = -2
]: nothing -> record {
    {
        id: $id
        status: $status
        item_state: (if $item_state == '' { null } else { $item_state })
        claim_state: (if $claim_state == '' { null } else { $claim_state })
        pr: $pr
        triage: $triage
        open_linked: $open_linked
        in_progress_linked: $in_progress_linked
        branch_published: $branch_published
        park_reason: (if $park_reason == '' { null } else { $park_reason })
        preserve: $preserve
        completed_hours_ago: (if $completed_hours_ago == -1 { null } else { $completed_hours_ago })
        retained: (if $retained == -2 { null } else { ($retained == 1) })
    }
}

# ── Invariant 1: deletion safety (work#2055) ────────────────────────────

# The post-fix deletion evaluator over one board row: the ten-blocker
# replica of fabro-server's evaluate_deletion_blockers, wired to the
# board vocabulary. The presence pin below holds the real Rust code in
# step with this replica's anchor names.
def deletion-blockers [run: record]: nothing -> list<string> {
    mut b = []
    if $run.status in ['running'] { $b = ($b | append 'run_active') }
    if $run.status == 'human_needed' { $b = ($b | append 'human_needed') }
    if ($run.claim_state in ['granted' 'active']) { $b = ($b | append 'live_claim') }
    if ('untriaged' in $run.triage) { $b = ($b | append 'untriaged_observations') }
    if ('filing_blocked' in $run.triage) { $b = ($b | append 'filing_blocked') }
    if $run.open_linked > 0 { $b = ($b | append 'open_linked_items') }
    if $run.in_progress_linked > 0 { $b = ($b | append 'in_progress_linked_items') }
    # The work#2055 branch: the current-item association blocks while
    # the item is open, however terminal the run reads.
    if $run.item_state == 'open' { $b = ($b | append 'open_current_work_item') }
    if $run.pr in ['unknown' 'open'] { $b = ($b | append 'pr_open') }
    if $run.pr == 'none' and ($run.branch_published) { $b = ($b | append 'publish_without_pr') }
    $b
}

# The PRE-FIX evaluator: 2026-12-07's shape, minus the current-item
# branch — the regression proof's sparring partner.
def pre-fix-deletion-blockers [run: record]: nothing -> list<string> {
    let post = (deletion-blockers $run)
    if $run.item_state == 'open' {
        $post | where {|b| $b != 'open_current_work_item' }
    } else {
        $post
    }
}

def deletable? [run: record]: nothing -> bool {
    (deletion-blockers $run | is-empty)
}

# The deletion-safety invariant predicate: a deletable row satisfies
# every safety condition. Violations are the property's teeth.
def deletion-safety-violations [run: record]: nothing -> list<string> {
    mut v = []
    if (deletable? $run) {
        if $run.item_state == 'open' { $v = ($v | append 'open current_work_item on a deletable run') }
        if ($run.claim_state in ['granted' 'active']) { $v = ($v | append 'live claim on a deletable run') }
        if ($run.pr in ['open' 'unknown']) { $v = ($v | append 'open or unknown PR on a deletable run') }
        if ('untriaged' in $run.triage) { $v = ($v | append 'untriaged triageable observation on a deletable run') }
        if ('filing_blocked' in $run.triage) { $v = ($v | append 'filing_blocked observation on a deletable run') }
    }
    $v
}

# ── Invariant 2: claim lifecycle (work#2055's second gap) ───────────────

# Board claims: {run_id, state}. The property: every granted/active
# claim resolves to a run in the board and that run is live
# (non-terminal); no terminal run still holds a live claim — the
# resumed-terminal release gap.
def claim-lifecycle-violations [runs: list<record>, claims: list<record>]: nothing -> list<string> {
    mut v = []
    for c in $claims {
        if (not ($c.state in ['granted' 'active'])) { continue }
        let owner = ($runs | where {|r| $r.id == $c.run_id })
        if (($owner | is-empty)) {
            $v = ($v | append ('claim of run ' + $c.run_id + ' resolves to no run in the board'))
            continue
        }
        let status = ($owner | first).status
        if ($status in ['succeeded' 'failed' 'dead']) {
            $v = ($v | append ('live claim outlives the terminal completion of run ' + $c.run_id + ' — the release gap'))
        }
    }
    for r in $runs {
        if ($r.status in ['succeeded' 'failed' 'dead']) and ($r.claim_state in ['granted' 'active']) {
            $v = ($v | append ('terminal run ' + $r.id + ' still holds a live claim'))
        }
    }
    $v
}

# ── Invariant 3: reap protection (work#168) ─────────────────────────────

# The reap-candidate replica of fork_run_retention's reap_candidates
# plus its preserve gate: terminal Succeeded/Failed/Dead, past the floor
# or under the brake, sandbox present, not already reaped. HumanNeeded,
# parked and running rows are NEVER candidates (the candidate filter);
# preserve rows are never candidates either (the pass's own gate — the
# board vocabulary carries the flag, so the replica folds both layers);
# the brake widens the age window only.
def reap-candidates [runs: list<record>, floor_hours: int, brake: bool]: nothing -> list<string> {
    if $floor_hours == 0 { return [] }
    $runs
    | where {|r| ($r.status in ['succeeded' 'failed' 'dead']) and ($r.completed_hours_ago != null) and (($r.completed_hours_ago >= $floor_hours) or $brake) and ($r.retained != false) and (not $r.preserve) }
    | get id
}

# The protection property over a candidate set: every candidate is a
# terminal row, never HumanNeeded, never parked, never preserved — the
# brake included.
def reap-protection-violations [runs: list<record>, candidates: list<string>]: nothing -> list<string> {
    mut v = []
    for id in $candidates {
        let row = ($runs | where {|r| $r.id == $id } | first)
        if (not ($row.status in ['succeeded' 'failed' 'dead'])) {
            $v = ($v | append ('reap candidate ' + $id + ' is not terminal: ' + $row.status))
        }
        if $row.status == 'human_needed' { $v = ($v | append ('reap candidate ' + $id + ' waits for a human answer')) }
        if $row.status == 'parked' { $v = ($v | append ('reap candidate ' + $id + ' is a resumable park')) }
        if $row.preserve { $v = ($v | append ('reap candidate ' + $id + ' carries the preserve flag')) }
    }
    $v
}

# ── Invariant 4: park disposition (work#2041/#2043) ─────────────────────

def park-disposition-violations [runs: list<record>]: nothing -> list<string> {
    mut v = []
    for r in $runs {
        if $r.status != 'parked' { continue }
        let associated = (($r.claim_state != null) or ($r.item_state != null))
        if (not $associated) and ($r.park_reason == null) {
            $v = ($v | append ('parked run ' + $r.id + ' carries no claim, no item association and no park reason'))
        }
    }
    $v
}

# ── Boards ──────────────────────────────────────────────────────────────

# The healthy mixed board: the composition the unit fixtures never
# built — a running claimed run, a HumanNeeded run, a resumed park with
# its claim intact and a park reason, a quota-window park, a trunk-move
# checkout window (a terminal run whose branch stands under the publish
# blocker), and a settled terminal run.
def healthy-mixed-board []: nothing -> list<record> {
    [
    (run-row '01R1' 'running' --claim-state 'granted' --item-state 'open')
    (run-row '01R2' 'human_needed' --claim-state 'active' --item-state 'open')
    (run-row '01R3' 'parked' --claim-state 'granted' --item-state 'open' --park-reason 'resumable park: reviewer bounce')
    (run-row '01R4' 'parked' --park-reason 'quota window: fire held for capacity')
    (run-row '01R5' 'succeeded' --item-state 'closed' --claim-state 'released' --pr 'merged' --completed-hours-ago 48 --retained 1)
    (run-row '01R6' 'failed' --claim-state 'released' --pr 'none' --branch-published --completed-hours-ago 72 --retained 1)
]
}

# The work#2055 incident board: a SUCCEEDED run whose current_work_item
# resolves to an OPEN item, everything else clean — the shape that read
# deletable in production.
def w2055-incident-board []: nothing -> list<record> {
    [
    (run-row '01I1' 'succeeded' --item-state 'open' --completed-hours-ago 24 --retained 1)
]
}

# The claim-lifecycle incident boards: an orphan claim (granted for a
# run absent from the board) and the resumed-terminal zombie (a live
# claim outliving a terminal completion — work#2055's second gap).
def orphan-claim-board []: nothing -> list<record> {
    [
    (run-row '01C1' 'running' --claim-state 'granted' --item-state 'open')
]
}
def orphan-claims []: nothing -> list<record> {
    [
    {run_id: '01C9', state: 'granted'}
]
}

def zombie-claim-board []: nothing -> list<record> {
    [
    (run-row '01Z1' 'succeeded' --claim-state 'granted' --item-state 'open' --completed-hours-ago 6 --retained 1)
]
}

# The reap incident board: terminal rows past the floor beside every
# protected shape — HumanNeeded, a resumable park, a preserve-flagged
# terminal row, and a young terminal row under no brake.
def reap-incident-board []: nothing -> list<record> {
    [
    (run-row '01H1' 'human_needed' --claim-state 'active' --completed-hours-ago 100 --retained 1)
    (run-row '01H2' 'parked' --park-reason 'resumable park' --completed-hours-ago 100 --retained 1)
    (run-row '01H3' 'succeeded' --preserve --completed-hours-ago 100 --retained 1)
    (run-row '01H4' 'succeeded' --completed-hours-ago 1 --retained 1)
    (run-row '01H5' 'succeeded' --completed-hours-ago 48 --retained 1)
    (run-row '01H6' 'dead' --completed-hours-ago 60 --retained 1)
]
}

# The park-disposition incident board: a parked run with no claim, no
# item association and no park reason — the work#2041/#2043 composition
# class's silent shape.
def park-incident-board []: nothing -> list<record> {
    [
    (run-row '01P1' 'parked')
]
}

# ── Presence pins (the lane's wiring and Rust teeth) ────────────────────

def require-anchor [path: string, needle: string, what: string]: nothing -> nothing {
    if (not ($ROOT | path join $path | path exists)) {
        fail ('presence pin: ' + $path + ' vanished — ' + $what)
    }
    let text = (open --raw ($ROOT | path join $path))
    if (not ($text | str contains $needle)) {
        fail ('presence pin: ' + $path + ' no longer names ' + $needle + ' — ' + $what)
    }
}

def presence-pins []: nothing -> nothing {
    # The exhaustive deletion-safety property and the pre-fix
    # regression proof (the Rust teeth of invariant 1).
    require-anchor 'lib/apps/fabro-server/src/server/deletion_safety_invariant_tests.rs' 'deletion_safety_invariant_holds_over_every_fact_shape' 'the exhaustive deletion-safety property must survive'
    require-anchor 'lib/apps/fabro-server/src/server/deletion_safety_invariant_tests.rs' 'pre_fix_evaluator_reads_the_incident_board_deletable' 'the work#2055 regression proof must survive'
    # The shared blocker vocabulary still carries the current-item code.
    require-anchor 'lib/foundation/fabro-types/src/deletion.rs' 'OpenCurrentWorkItem' 'the work#2055 blocker code must stay in the shared vocabulary'
    # The reap candidate filter (invariant 3's Rust home).
    require-anchor 'lib/apps/fabro-server/src/server/fork_run_retention.rs' 'reap_candidates' 'the reap candidate filter must survive'
    # The lane's own wiring: this battery registered in the gate's
    # battery runner and in the verify implementer lane.
    require-anchor '.fabro/scripts/battery-runner.nu' 'safety-invariants-fixtures.nu' 'the battery must stay registered in battery-runner BATTERIES — a silent deletion ends the every-gate lane'
    require-anchor 'scripts/verify.nu' 'safety-invariants-fixtures.nu' 'the verify implementer lane must keep running the safety-invariants battery'
    pass 'presence-pins'
}

# ── The lane ────────────────────────────────────────────────────────────

def expect-green [case: string, violations: list<string>]: nothing -> nothing {
    if (($violations | is-not-empty)) {
        fail ("case '" + $case + "': the invariant must hold — " + ($violations | str join '; '))
    }
    pass $case
}

def expect-red [case: string, violations: list<string>]: nothing -> nothing {
    if (($violations | is-empty)) {
        fail ("case '" + $case + "': the invariant predicate lost its teeth — it must RED on this incident shape")
    }
    pass $case
}

def main [] {
    presence-pins

    # 1. deletion safety over the healthy mixed board — every row.
    for r in (healthy-mixed-board) {
        expect-green ('deletion-safety-healthy:' + $r.id) (deletion-safety-violations $r)
    }

    # 2. The work#2055 incident board: the POST-FIX evaluator blocks it
    #    and the invariant holds.
    for r in (w2055-incident-board) {
        if (deletable? $r) {
            fail 'case work-2055-incident: the post-fix replica reads the incident board deletable — the current-item branch is gone from the evaluator replica'
        }
        if ('open_current_work_item' not-in (deletion-blockers $r)) {
            fail 'case work-2055-incident: the blocker set must name open_current_work_item'
        }
        expect-green 'deletion-safety-work-2055-incident-post-fix' (deletion-safety-violations $r)
    }

    # 3. The regression proof (the item's closes-when bullet): the
    #    invariant test FAILS on the pre-fix evaluator. The pre-fix
    #    verdict reads the incident row deletable while the row carries
    #    an open current item — the violation the property exists to
    #    name, reproduced and recorded.
    for r in (w2055-incident-board) {
        let pre_fix = (pre-fix-deletion-blockers $r)
        if (not ($pre_fix | is-empty)) {
            fail 'case work-2055-pre-fix-proof: the pre-fix replica must read the incident board deletable — the regression proof lost its shape'
        }
        let violation = (($pre_fix | is-empty) and ($r.item_state == 'open'))
        if (not $violation) {
            fail 'case work-2055-pre-fix-proof: the pre-fix deletable verdict must stand over an open current item — the recorded failure'
        }
        pass 'deletion-safety-fails-on-the-pre-fix-evaluator'
    }

    # 4. claim lifecycle: the healthy board's live claims all resolve to
    #    live runs; no terminal row holds one.
    let healthy_claims = [
        {run_id: '01R1', state: 'granted'}
        {run_id: '01R2', state: 'active'}
        {run_id: '01R3', state: 'granted'}
    ]
    expect-green 'claim-lifecycle-healthy' (claim-lifecycle-violations (healthy-mixed-board) $healthy_claims)

    # 5. claim lifecycle teeth: the orphan claim and the
    #    resumed-terminal zombie both RED.
    expect-red 'claim-lifecycle-orphan-claim' (claim-lifecycle-violations (orphan-claim-board) (orphan-claims))
    expect-red 'claim-lifecycle-zombie-claim' (claim-lifecycle-violations (zombie-claim-board) [])

    # 6. reap protection: the candidates over the incident board are
    #    exactly the old terminal rows — never HumanNeeded, never the
    #    park, never preserve, never the young row under no brake.
    let candidates = (reap-candidates (reap-incident-board) 24 false)
    if ('01H1' in $candidates) { fail 'case reap-protection: a HumanNeeded run became a reap candidate' }
    if ('01H2' in $candidates) { fail 'case reap-protection: a resumable park became a reap candidate' }
    if ('01H3' in $candidates) { fail 'case reap-protection: a preserve-flagged run became a reap candidate' }
    if ('01H4' in $candidates) { fail 'case reap-protection: a young terminal run reaped past the floor without the brake' }
    if ('01H5' not-in $candidates) { fail 'case reap-protection: the old terminal row must be a candidate' }
    if ('01H6' not-in $candidates) { fail 'case reap-protection: the old dead row must be a candidate' }
    expect-green 'reap-protection-healthy' (reap-protection-violations (reap-incident-board) $candidates)

    # 7. reap protection teeth: the brake widens the AGE window only —
    #    the protected shapes stay out of the candidate set under it.
    let brake_candidates = (reap-candidates (reap-incident-board) 24 true)
    if ('01H1' in $brake_candidates) { fail 'case reap-protection-brake: the brake must never admit a HumanNeeded run' }
    if ('01H2' in $brake_candidates) { fail 'case reap-protection-brake: the brake must never admit a park' }
    if ('01H3' in $brake_candidates) { fail 'case reap-protection-brake: the brake must never admit a preserve-flagged run' }
    if ('01H4' not-in $brake_candidates) { fail 'case reap-protection-brake: the brake must widen the age window for the young terminal row' }
    expect-green 'reap-protection-brake' (reap-protection-violations (reap-incident-board) $brake_candidates)

    # 8. reap protection teeth: a candidate set that admits a protected
    #    shape REDS the property.
    expect-red 'reap-protection-red-on-a-protected-candidate' (reap-protection-violations (reap-incident-board) ['01H1' '01H2' '01H3'])

    # 9. park disposition: the healthy board's parks all carry their
    #    disposition; the incident board's silent park REDS.
    expect-green 'park-disposition-healthy' (park-disposition-violations (healthy-mixed-board))
    expect-red 'park-disposition-silent-park' (park-disposition-violations (park-incident-board))

    print 'safety-invariants-fixtures: all cases green'
}
