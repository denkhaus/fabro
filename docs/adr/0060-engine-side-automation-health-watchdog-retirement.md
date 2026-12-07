# ADR-0060: Engine-side automation health retires the project watchdog

Date: 2026-12-07
Status: Accepted
Work item: denkhaus/work#1931

## Context

The line's health signals accumulated inside the project watchdog
workflow (`.fabro/workflows/watchdog/`, ADR-0039 stage F) were generic
scheduler concerns wearing a project costume: the workflow's scripts
named the project's gears and read the server's own read models back
through the run channel to re-derive stall windows client-side — the
ADR-0052 violation shape (a second fabro project would need its own
copy). Three fixes had already patched the same check
(work#1763 skip arm, work#1928 re-arm false alarm, work#1438's
lap-latency blind spot still open) — the ADR-0028 second-patch signal.

Meanwhile the engine already held the substrate: the scheduler computes
fire drift, the breaker (fabro-3d97) auto-pauses repeat failures with
one aggregated notification, skip records carry reasons
(work#1716), and the quiet-cause door (work#1459) classifies "why is
the line quiet" once server-side.

## Decision

**Automation health is an engine facility in
`lib/components/fabro-automation` (`src/health.rs`), evaluated
server-side over a DECLARED policy.**

- **Declaration (public contract):** every schedule trigger may declare
  a `health_policy` — `stall_intervals` (default 3, the tick window),
  `grace_minutes` (default 60), `lap_latency_minutes` (default 120).
  Input on create/replace, part of the automation revision. The engine
  references triggers generically; no workflow name exists in engine
  code (ADR-0052 holds).
- **Four benign states:** `exempt` (disabled — the user's pause is
  authoritative), `grace` (fresh enablement, work#1928: the re-arm
  itself must never read as a stall), `in_flight` (a lap is running),
  `healthy` (a fresh pass, a fresh skip, or a quiet with a known cause
  as the quiet-cause door classifies it).
- **Two alarm states:** `stalled` — enabled, past grace, nothing
  produced in the declared window (the silent stall, the retired
  watchdog's `drift_lag` alarm); `hung` — a non-gated run in flight
  past the lap-latency window (work#1438's demand, generalized: the
  hung-run signal the drift detector cannot see; a gated lap — blocked
  or paused on a human — never hangs, ADR-0045).
- **Surfacing:** the automations status door (`GET /automations`,
  `fabro automations status`) carries the derived `health` state per
  trigger beside the quiet-cause verdict and fire drift. A trip emits
  one WARN event plus exactly ONE aggregated Slack notification per
  episode (the breaker's precedent, fabro-3d97), latched per trigger
  and re-armed when the trigger leaves the alarm.
- **No auto-repair actuator:** the facility surfaces and notifies,
  nothing more. Any fire/reset action from a run remains needs-user
  (ADR-0019).
- **Enablement anchor:** the store stamps `enabled_at` on the
  disabled → enabled flip (and on create), carrying it across replaces
  that keep the trigger enabled — the grace arm's anchor
  (work#1928's fix, decided as the recorded-enablement signal).

## The project watchdog retires

`.fabro/workflows/watchdog/` (workflow, scripts, smokes) is deleted in
the same change. Evidence: the stall arms are superseded by
`ScheduleHealth::evaluate` and pinned per state by the
`fabro-automation` health suite (`health.rs` tests: exempt, grace,
in-flight, skip-healthy, known-cause-healthy, stalled, hung); the
engine alarm path is pinned by the `fabro-server`
`automation_health` suite (episode latch, hung vs gated, notifier
wiring) and the status-door surfacing by the `fabro-server` API
conformance tests plus the `fabro-cli` status tests. The smoke battery
(`.fabro/scripts/battery-runner.nu`) and the lane-commons pins dropped
their watchdog entries; the workflow-shape snapshot
(`fabro-dot`) no longer lists the workflow.

The status-split check (work#1752) retired WITH the workflow — it was
the watchdog's second rule, not an engine concern, and no engine item
demands it. Should the family (#822/#845/#1586) resurface, it returns
as its own decision.

**Operator follow-up (the one thing this change cannot do): the
production server still carries the `watchdog` automation row; an
operator must disable it (the row is the pause-authoritative surface
this ADR itself describes).** Filing a follow-up for it is recorded
with the run's observations.

## Consequences

- work#1928 (re-arm false stall), work#1438 (lap latency) and
  work#1763's skip-arm class are absorbed here — the fix IS the
  facility, not a third patch on the project check (ADR-0028).
- The scheduler's in-loop lag watchdog (fabro-79d8) stays: its WARN is
  the log-ingestible event channel; the health facility adds the
  aggregated notification and the hung-run alarm. Their stall arms
  agree by construction (both read the quiet-cause verdict under the
  same window).
- The scheduler-wedge blindness (work#1143) remains a HOST-layer
  concern and stays outside this facility: tofu vitals, rootprint
  silence, session line-watches. The health facility runs inside the
  scheduler loop and cannot see the loop's own wedge — the tick bound
  (work#1510) and the host layer own that class.
- The breaker docstring's stall-visibility assignment moved to the
  health facility (a repeated `HumanNeeded` ask still neither counts
  nor resets the breaker).
