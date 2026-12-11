#!/usr/bin/env nu
# The terminal-run-status vocabulary (denkhaus/work#1446, arch candidate
# C2): "Is this run finished?" is GLOSSARY domain vocabulary, but six
# consumers each spelled their own list — and the lists disagreed
# (push-gate knew no human_needed and no dead; stall-check and the shim
# knew no canceled spellings; salvage-pull knew three kinds;
# run_workflow compared against one). One predicate, one list, consumed
# everywhere.
#
# THE KIND SET: the engine's wire vocabulary is fabro-types
# `RunStatusKind` (snake_case serde) — its terminal family is exactly
# succeeded / failed / human_needed / dead (`RunStatus::is_terminal`,
# work#1072: the decision request is TERMINAL, never a failure or a
# block). The work#1908 flip (ADR-0045 amended 2026-12-03) keeps that
# terminality: `human_needed` STAYS terminal, the park population moves
# to the non-terminal `Blocked { Parked }`, and the answer resumes the
# SAME run. The claim-hold semantics of the waiting family live in the
# Rust seam (fabro-work hold.rs) — the push gate's classification moved
# server-side through the verdict door (denkhaus/work#1474), so the
# consumer split ADR-0045 P3 once planned for THIS module landed in
# hold.rs instead. What remains here serves the purely-offline
# consumers only (the shim, the salvage tools, run_workflow).
#
# A CANCELLED run is a different thing: petri's engine-level
# `RunStatus::Cancelled` maps to platform `Failed { reason:
# FailureReason::Cancelled }` — NEITHER canceled spelling is ever
# emitted as a status kind. Both spellings stay ACCEPTED here because
# the platform's own FromStr accepts both ("canceled" | "cancelled")
# and the retired consumers spelled them; the predicate never narrows a
# spelling a consumer used to accept.
#
# Decided semantics (Jev pre-screen 2026-11-18, terminal_not_blocking,
# work#1446): human_needed counts as terminal EVERYWHERE — a parked run
# never blocks pushes by itself; an actually-held claim still blocks,
# now through the server door's classification (work#1474), never a
# rule in this module.
#
# Pins: .fabro/scripts/lane-commons-fixtures.nu and the watchdog stall
# smoke's graph arm (work#1168 fold).

# The terminal family: the four kinds the engine emits, then the two
# canceled spellings it accepts but never emits. A platform-side rename
# of a kind lands as an unknown string — never terminal — so every
# consumer's posture on an unknown kind is the conservative one
# (the salvage tools refuse the run; the watchdog counts no completed
# pass).
export const TERMINAL_KINDS = [succeeded failed human_needed dead canceled cancelled]

# The one green kind (the integration verdict: run_workflow integrates
# nothing but a succeeded run).
export const SUCCESS_KIND = 'succeeded'

# Is this status kind a terminal one? Unknown kinds are NOT terminal —
# every consumer's posture on an unknown kind is the conservative one
# (the salvage tools refuse the run; the watchdog counts no completed
# pass).
export def is-terminal-kind [kind: string]: nothing -> bool {
    $kind in $TERMINAL_KINDS
}

# Is this status kind THE green one? (run_workflow's integration gate.)
export def is-success-kind [kind: string]: nothing -> bool {
    $kind == $SUCCESS_KIND
}

# The decision-request kind (work#1072): the run itself asks for a human —
# the adjudicator fast-path parks such runs LLM-free. One spelled home
# beside the other single-kind predicate so no consumer re-types the
# literal (the work#1446 same-file adoption).
export const HUMAN_NEEDED_KIND = 'human_needed'

export def is-human-needed-kind [kind: string]: nothing -> bool {
    $kind == $HUMAN_NEEDED_KIND
}


# The finished parks (denkhaus/work#2155): the blocked reasons whose
# worker HAS FINISHED — the twin of the Rust seam's
# `RunStatus::is_finished_park` / `FINISHED_PARK_REASONS` (parked,
# soft_stop, owner_pending). A blocked run on one of these stands in
# the blocked column on a concluded worker and reaches the adjudication
# queue; a quota park (its worker is in flight) and the active block
# never do. The Rust slice is the source — a rename lands here as a
# review finding, the shim's queue admission is pinned by the
# adjudicator smokes.
export const FINISHED_PARK_REASONS = [parked soft_stop owner_pending]

# Is this (status kind, blocked reason) pair a finished park? An
# unknown kind or reason is NOT a park — the conservative answer.
export def is-finished-park [kind: string, reason: any]: nothing -> bool {
    ($kind == 'blocked') and ($reason in $FINISHED_PARK_REASONS)
}
