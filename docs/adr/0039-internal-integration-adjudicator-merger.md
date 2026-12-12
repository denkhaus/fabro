# ADR-0039: Internal integration — the adjudicator–merger architecture

## Status

Accepted (2026-11-01). Supersedes the filing arm of ADR-0038 stage 4
(the run-end observation filing hook strips before the next deploy
window). Extends ADR-0038's observation records into the orchestration
substrate. Subsumes the dogfood-gate retirement epic
(denkhaus/work#1081) as its premise. Epic carrier:
denkhaus/work#1107.
Amended 2026-12-06 (denkhaus/work#1968, the operator's contract):
decision 6 gains a second close arm and a fourth `merge` verdict —
`verified`. Whether something really landed is an AGENT STEP (the
line never certifies itself), and the close is authorized by the
ADJUDICATOR'S VERDICT, never by a note. The details sit in decision 6
and in "The verified park" below.

## Context

Three incident classes proved that a run cannot manage its own
aftermath:

- A `deferred-action: none` journal observation became a junk tracker
  item (fabro-30a5): prose markers parsed by string guards.
- A marker vocabulary mismatch (`deferred-action:` vs `exemption:`)
  silently dropped a filing; the TypeScript client drifted out of sync
  with nothing remembering the arm (run 01M673H9C4).
- The run-end filing hook's LLM distillation drops observations
  intermittently (a known ~40 percent flake).

Two structural faults sit under them:

- **Conflict of interest.** The run that produced the work also closes
  the work item it worked on. Every discipline gate (the
  closed-with-no-patch gate fabro-02c4 and its siblings) is a patch
  over this one structure.
- **The closure radius is a fiction inside a run.** The radius spans
  observations from ALL runs of an item (`runs_for_item`); a single
  run cannot oversee it. The closeout even files follow-ups unlinked
  so the radius gate in `work close` does not refuse.

Deploy windows cost hours end to end; the line deploys nothing it
will not use.

## Decision

1. **The develop run is the unit of work.** Its end product is a pull
   request carrying the performed work. It never closes its item,
   never files follow-ups, never judges itself.
2. **GitHub automerge and GitHub CI gates retire completely.**
   Verification and integration run inside fabro. The pull request
   stays an artefact (visibility, review surface), never a gate.
3. **The adjudicator** (a scheduler-driven serial workflow, HITL)
   reviews the observations of all runs one after another; reconciles
   painpoints, markers, and notes; files follow-up work items; watches
   the closure radius; asks the human operator for policy decisions;
   and runs in TWO passes: pass one marks `merge: enabled` on the run
   record; pass two closes the item once the merger marked
   `closable: enabled`.
4. **The merger** integrates every merge-enabled run of a
   repo/project, resolves merge conflicts, and marks `closable`. It
   owns technical integration, never the content verdict.
5. **Work-item administration** guarantees single assignment and lock
   discipline. **The lock is derived** — an item is locked while it
   has an active claim whose run is not yet merged (claim lifecycle
   `awaiting_merge`/`landed` already carries the halves). The picker
   refuses locked items; channel authorization refuses foreign
   closes. The lock span is claim to merge-complete.
6. **Orchestration fields** (glossary): two enum fields on the run
   record, one writer each — `merge: pending|parked|enabled|refused`
   (the adjudicator writes) and
   `closable: pending|parked|enabled|refused` (the merger writes), and
   `merge` alone takes a fourth value, `verified` (denkhaus/work#1968,
   below). `parked` in both fields is an operator escalation
   (adjudication policy fork; unresolvable merge conflict). Dataset
   fields are the ONLY coupling between workflows — no messaging
   conventions. Amended by ADR-0061 (landed 2026-12-12, PRs
   #958–#965): the writer is no longer last-write-wins — the mark door
   classifies every write against the transition table
   (`fabro_types::verdict_grammar`): a settled field takes no further
   write, and `refused` → `enabled` is legal only under the pool
   re-admission evidence shape.
7. **Mechanical fast path, agent where judgment is needed**: the
   trivial case (no markers, no painpoints, empty radius) closes
   mechanically without an LLM call; the agent pass runs only where
   judgment exists.
8. **HITL shape: corridor plus park.** The pass runs autonomously for
   clear cases. A true policy fork triggers an operator ask; no answer
   within the pass parks the run and pings Slack; the next pass
   resumes. The serial tick never blocks on a human.
9. **Three serial scheduler gears** (item-driven develop, run-driven
   adjudicator, merge-marker-driven merger), each with its own tick
   and `on_overlap: skip`, coupled only through orchestration fields.
   A dead-man watch alarms when a gear makes no progress. The
   conductor's serialize-at-run-complete fault (#1080) dissolves into
   this model.
10. **The closeout stage becomes the reporter**: a facts-only step
    reporting patch visibility and Dockerfile touches as observation
    records. The run reports facts; it never judges. The name
    `closeout` retires with its close authority.
11. **Markers are data fields on the observation record**: field
    `followup`, values `unfinished | exempt | minor` (the prose
    journal marker sweeps retire with the closeout's authority).
12. **Door symmetry** (user directive 2026-11-02): every orchestration
    surface exists as BOTH an agent tool and a CLI facade over the
    same endpoint and authorization, and the host-side test shim
    covers both — command stages (script twins) and agent stages
    (tool twins) can work every surface smoothly. Tool names derive
    mechanically from the CLI verb path (`fabro run queue` →
    `fabro_run_queue`). The workflow filter of the adjudication queue
    (stage-D part-2 grill) narrows decision 3: the adjudicator
    reviews the runs of the workflows on its worklist (initially
    `develop`), not literally every run in the store.

## The verified park (decision 6, second arm — denkhaus/work#1968)

The close door authorizes a worker's close under one of two arms; both
LAND the claim:

- **merge-complete** — the claim run's latest `closable` verdict is
  `enabled` (the merger integrated and smoked the pull request);
- **adjudicator-verified** — the claim run's latest `merge` verdict is
  `verified`, and the verdict RECORD's writer (`by_run`) is a run of a
  workflow declaring `work_item_close` (ADR-0052). The provenance is
  the record's: a note on the run — the planner's `already landed:`
  note, the lap's own journal — is never the marker.

`merge: verified` means the adjudicator verified the run's park
against the tree, per criterion: the item's demand is already
satisfied, or the run's basis is stale. Nothing merges and nothing is
refused. The verdict settles the run (it leaves the adjudication
queue) and HOLDS the claim under `VerifiedAwaitingClose` — the park pin
yields to a refusal, so the settling verdict must not be the refusal;
the close lands the claim. `verified` is legal on `merge` only.

Three fixed principles bind the shape: the adjudicator is the
verifier; the line never certifies itself; the claim holds until the
close. The already-landed park therefore re-enters the agent pass
UNGATED every lap (the one exception to the work#1523 item-movement
gate) until the blocked review settles it or the operator
dispositions it; the review's order is mark, close, note. The closing
pass sweeps `merge=verified` beside `closable=enabled`, so a close the
radius deferred never strands a run that already left the queue.

## Stage-G decisions (grilled 2026-11-06, sprint 80)

13. **The transition is a named commit series in one change**: strip
    (closeout → reporter + the planner arms), cull (workflow
    directories + GitHub CI), docs — one review, one push.
14. **The automation swap is a window ceremony**: the four gear
    automation creates and the five old automation deletes are runtime
    API operations at the fork.30 window, after the deploy. No code
    carrier (the #1007 one-shot-cutover-tools precedent); the
    constants' provenance lives in the epic and the watchdog's
    workflow.toml.
15. **The gear laps are the first enabled ticks**: deploy, swap
    automations, enable the gears one at a time — the first ticks ARE
    the supervised laps (each log-cross-checked); the lap IS the
    go-live.
16. **The planner's superseded-close arms retire outright** (#1115):
    stale-basis and already-landed findings become observation notes
    plus a PR-less run end; the chain refuses, the claim releases, and
    the item waits open for the human triage close. DEVIATION named:
    the agent pass does NOT superseded-close — the close door requires
    an active closable-enabled claim, so a refused-release item is
    unreachable for every worker.
17. **The workflow cull**: nineteen workflow directories deleted
    (conductor, loop, architect, merge-upstream, smoke, interview, and
    fourteen dead demos/one-shots) plus the GitHub CI files
    (dogfood-gate, rust, typescript). The chain and the hello test
    fixture survive. This class of workflow gets rebuilt on the
    cutover foundation when a need exists.
18. **The sweeps' successor channel**: reviewer residuals, implementer
    deferred-actions, and planner EXEMPTION arms are painpoint
    observation records (the stage-C trigger rule) — they force the
    adjudicator's agent pass, which files the follow-ups. The journal
    marker contracts retired with their consumer.
19. **Routed notes supersede the stage-C trigger rule** (#1146,
    grilled 2026-11-07, sprint 81): a painpoint still forces the
    adjudicator's agent pass immediately, AND a note whose machine
    head's `fact=` token names a routed class escalates too — the
    marker registry lives in the fast path; `lane-drained` is the
    first class, recorded by the develop start stage (#1144). An
    unclassified note never triggers anything, but it rides the agent
    pass's packet context whenever the pass runs. The classification
    seam moves to the reader: stages record neutral facts with stable
    heads; the adjudicator interprets.

## Consequences

- **Stage F strengthened (2026-12-05, denkhaus/work#1459):** the
  watchdog gear reads ONE door — the quiet-cause verdict (`quiet_cause`
  on each schedule trigger of the automations read model, classified
  server-side where the provider window, breaker, skip record and run
  history meet) — instead of re-deriving stall windows from the cron
  shapes. The tick-window (3x the tick interval, formerly this stage's
  prose constant) is the door's parameter; the CLI's drift flags and
  the scheduler's in-loop lag watchdog consume the same verdict, so a
  held line (provider window closed) no longer WARNs a stall anywhere.

- The fork.30 window carries no server payload (all server-side
  commits since fork.29 are hook substance) and slips until the
  adjudicator chain is ready; the stage-4 live proof and the
  `filing_enabled` settings checklist are cancelled. Stage C later
  added payload again (engine quartet bindings, the observation CLI,
  reporter facts); the user decision of the sprint-73 grill
  (2026-11-01) extends the slip: NOTHING deploys to mirtuell while the
  chain is in flight — the local fabro carries the current build and
  local testing covers it; the window runs once the work is complete.
- The transition is ONE cutover: adjudicator live, reporter renamed,
  closeout authority gone, hook stripped — lanes are empty, the
  adjudication queue starts empty.
- Stage 5 (radius view, denkhaus/work#1082) and #1098 shift behind
  the adjudicator.
- The revisor stays retired (ADR-0038 stage 4); its outbox/reconciler
  discipline returns as the adjudicator's fast-path reliability
  pattern.
- Upstream posture unchanged (ADR-0024): this is fork-private
  orchestration architecture.
