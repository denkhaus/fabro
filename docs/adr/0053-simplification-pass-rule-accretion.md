# ADR-0053: Simplification pass — retire the rule accretion that guards nothing

Date: 2026-11-29. Status: accepted (work#1540, retro sprint 94; the
operator's finding: "we are failing at our own rules on all levels — the
self-healing forces are being killed by them").

## Context

Retro sprint 94 found the line's rule inventory accreting faster than it
retired: grill-everything defaults, ceremony bundles, and tooling left
behind by retired surfaces. The ADR-0049 lesson is the template — the
biggest wall fell to ONE graph line, one gate flip, and prose deletion,
while the wall itself took months of accretion.

## Decision

A simplification pass walks the rule inventory and RETIRES what guards
nothing, with the retirement recorded and its evidence named. The
standing principle going forward (the closure bar of work#1540):

- The first response to the next incident is REMOVAL, not another layer.
- A rule that duplicates another rule merges into the one that owns it.
- A retired surface leaves no tooling, no docs, no pins behind (the
  work#990 cutover class).
- Grilling is for PIVOTAL forks (public contracts, standing-rule
  changes, irreversible shapes); naming details and internal keys
  decide inline and record.

## Retirements in this pass (evidence per item)

1. `.fabro/scripts/loop-digest.nu` DELETED — orphaned by the architect
   workflow's deletion (sprint-80 cull, ADR-0039 stage G): its consumer
   was the architect survey's analyze stage; repo-wide and
   `.agents/skills/iterate` caller search finds none (friction-score is
   the live session instrument; ADR-0029's mention is history).
2. `.fabro/scripts/verdict-note-cleanup.nu` DELETED — one-shot data
   remediation (work#1409) whose pass ran on production; zero callers
   anywhere. One-shot remediation scripts retire with their pass.
3. `scripts/run_workflow.nu` — the PR-less orchestration fast-exit
   (`const prless_workflows = ['conductor']`) retired: its only slug
   was deleted with the conductor workflow. The fabro-4acd race note
   survives (PR absence in the wait JSON is never orchestration
   evidence); a future PR-less workflow reintroduces the slug list.
4. `prompt-lint.nu` / `battery-runner.nu` / `qualitygate.nu` header
   comments named retired surfaces (conductor/loop workflow gates and
   testers) as live callers — corrected to reality; the
   `check-run-scope loop` arm stays as the manual probe it now is.

## Deferred (not landable from a develop run)

The grill-default recalibration and the ceremony-bundle shrink inside
the iterate skill live in `.agents/skills/iterate/**` — fs_hide for the
develop line (ADR-0049). They are the local session's surface; the
develop line records the deferral, never edits the mirror.
