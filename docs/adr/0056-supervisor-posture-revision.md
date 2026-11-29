# ADR-0056: Supervisor posture revision — PR-create, provenance-marked comments, grants reconciliation

- Status: Accepted
- Date: 2026-11-29
- Deciders: user + agent (run-recovery grilling session)
- Related: ADR-0046 (supervisor capability — amended by this ADR and by ADR-0054, the registry door audit that landed part 1), ADR-0052
  (doors authorize through declared grants), ADR-0032 (tracker),
  work#1709 (supervisor scope on work doors)

## Context

ADR-0046 granted Ask Fabro's supervisor the full run-tool registry — "a
supervisor holding `run_mark`, `run_merge` and `work_close` can break the
line". The ADR-0052 door chain authorizes every write through the WRITER
RUN's declared grants; runless supervisor sessions mint a worker token whose
run id names no real run, so the verdict and merge doors refuse every session
shape that holds the tools. `run_mark` and `run_merge` are dead letters
(proven 2026-11-29 on run 01M8J7ARNM933J51MMYP6962JG: the operator's park
attempt and the supervisor's announced merge-fire would both have failed the
doors). Meanwhile the same run showed the real gaps: the supervisor diagnosed
the failure and filed the defect item, then needed a human hand for the pull
request; and when the tracker answer channel needed a correction, it could
not write one.

## Decision

1. **Registry cleanup is bug work** (denkhaus/work#1755, p1): the supervisor
   registry is audited against the doors; `fabro_run_merge` leaves the
   registry — the merger gear and the human own merging, serialization and
   smoke stay intact — and `fabro_run_mark` leaves unless a parked-only door
   lands first. ADR-0046's "can break the line" sentence is superseded by the
   audited reality.
2. **New grants** (denkhaus/work#1753): `fabro_run_pull_request_create`
   wraps the existing PR-create door — opening a PR is reversible and
   reviewable, and the supervisor may close the landing loop it diagnosed —
   and `fabro_work_comment_create` adds a comment write door whose bodies
   carry mandatory machine-readable provenance marking, so humans and gears
   read the author.
3. **Merge discipline unchanged:** soft confirm stays in the supervisor
   prompt; no supervisor merge path exists or is planned.
4. **Nothing here keys on a workflow name** (ADR-0052): doors gain
   capabilities by principal scope and declared grants, never by slug.

## Consequences

The supervisor's honest powers are: diagnose over the full read surface, file
and link work items, open pull requests, post provenance-marked comments, and
watch through read doors. Verdicts and merges stay with the gears and the
human. The tracker comment surface stops being human-only; provenance marking
is the compensating control.

## Standing (checked 2026-11-29, late)

- Decision 1 (the registry cleanup) landed as ADR-0054, the registry door
  audit (denkhaus/work#1755): `run_mark` and `run_merge` left the registry.
- Decision 2 (the two new grants, denkhaus/work#1753) is NOT on the trunk:
  neither `fabro_run_pull_request_create` nor `fabro_work_comment_create`
  exists in `lib/`, `.fabro/` or `docs/`. It stays an open demand.
- Decisions 3 and 4 hold unchanged.
