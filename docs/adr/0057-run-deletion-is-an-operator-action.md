# ADR-0057: Run deletion is an operator action gated on deletability

- Status: Accepted
- Date: 2026-11-30
- Deciders: user + agent (grill-with-docs session)
- Related: ADR-0039 (observation records, triage, door symmetry),
  ADR-0048 (records die with the run, run retention), ADR-0050
  (materialized tracker view), ADR-0033 (written language),
  denkhaus/work#1842 (the indicator), denkhaus/work#1843 (the delete
  door), denkhaus/work#1844 (observations prompts on notes)

## Context

An operator wants to delete runs at a glance, without checking every
condition by hand, and wants to be sure that nothing of value disappears
with a run: no untriaged painpoint, no untriaged deferred, and the
originating record still present while a work item filed from it is
being worked.

Three things stood in the way:

1. **Archive and deletion were coupled.** The glossary defined run
   retention as the scheduled deletion of archived runs older than a
   configured age. Operators archive to take a run out of view, not to
   have it deleted later. The scheduled pass was switched off in
   production.
2. **"Reviewed" had no definition.** The glossary said "a reviewed run
   is deletable" without saying what reviewed means.
3. **Deleting left orphans.** The delete door removed the run, its stream
   and its records, but not the observation links, the triage decisions
   or the materialized triage state, and it checked no precondition
   beyond the run not being active.

## Decisions

### 1. Deletable is a term, derived, never a verdict

A run is **deletable** when no deletion blocker stands on it. The
fields are `deletable` and `deletion_blockers`. The indicator is
computed from facts, in the manner of the triage state: it is not a mark
set by an agent and can be stale only as far as its sources are.

### 2. Nine blockers, each a code

`run_active`, `human_needed`, `live_claim`, `untriaged_observations`,
`filing_blocked`, `open_linked_items`,
`in_progress_linked_items`, `pr_open`, `publish_without_pr`.

A record is settled when its derived triage state is `closed` or
`reviewed`. A run without a pull request passes the pull request
condition; a run that published a branch, or whose pull request
creation failed, does not. An unknown pull request state counts as
open.

### 3. The cut in the tree is one level

Only directly linked items block a run. A run protects its records while
a directly linked item is open; when a later run works that item, its
reasons live in that later run, whose own deletability protects them.
The chain is protected level by level. Nobody walks the tree, and the
indicator never waits on items of items.

### 4. Two sources, split by store

The run row stores the run-local blockers; the projector writes them in
the same transaction as the projection. The state of linked items and
live claims lives in the work store and is evaluated once per visible
page from the materialized tracker view: no forge call while paging.

### 5. The door is the authority

Every delete path checks every blocker before deleting: the single door,
the batch door and the manual prune. A blocked run is refused with its
codes. The operator surface has no bypass; `force` stays reserved for the
system path of a stuck delete.

### 6. Archive and deletion are separate

Archiving hides a run and changes nothing else. Deleting is explicit and
independent of the archive state. The scheduled run retention retires
with its configuration key. ADR-0048 is amended accordingly. The sandbox
reap stays: it removes a terminal run's sandbox and storage, not its
metadata.

### 7. Deleting removes the chain state with the run

Observation links, triage decisions and the materialized triage state of
a run's records are removed together with the records. Claim rows stay as
released history; the run tombstone stays.

### 8. The followup marker is superseded

The followup marker of ADR-0039 decision 11 was never built. Its
`unfinished` case is the `deferred` category; its other two cases are
`note`. No blocker is defined for it.

### 9. A note never triggers an agent step

Notes are swept by no workflow and file nothing. A follow-on demand is a
`deferred`, never a note. Every observations prompt conveys this.

## Consequences

- The glossary is corrected in five places: the triage state is
  materialized and has six values; a note never triggers a step; the
  deletion removes the chain state; run retention is no longer a
  scheduled deletion; the followup marker is gone.
- The run list's observation counts move to the derived triage state, so
  a `reviewed` record no longer shows as untriaged.
- Deleting becomes safe to do quickly, and archive becomes what
  operators already used it for.
