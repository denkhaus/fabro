# ADR-0054: The supervisor registry is door-audited — no dead letters

- Status: Accepted
- Date: 2026-11-29
- Deciders: user + agent (develop run, denkhaus/work#1755)
- Related: ADR-0046 (the supervisor capability), ADR-0052 (engine knows no
  project workflow by name), ADR-0038 (observations belong to a stage),
  ADR-0039 (the verdict/merge door chain), ADR-0019 (least privilege)
- Amends: ADR-0046's registry list and merge soft-confirm mechanics;
  GLOSSARY.md "Orchestration fields"

## Context

ADR-0046 granted Ask Fabro's supervisor the "full run-tool registry" and
recorded the capability tension as "a supervisor holding `run_mark`,
`run_merge` and `work_close` can break the line". ADR-0052 then moved every
write door onto the WRITER run's declared `[run.grants]` — and the two
postures never met:

- **Runless supervisor sessions** (the global conversation) mint a worker
  token whose `run_id` is a fresh throwaway id naming no real run
  (`handler/sessions.rs`). `grants_for_writer` loads the writer's stored run
  spec; for a throwaway id there is no projection, so every grants-gated
  door refuses.
- **Docked full-access sessions** anchor to a regular run — for the fabro
  line, a develop run — whose workflow declares no verdict fields, no merge
  grant, no work-item-close grant.

Net: `fabro_run_mark` and `fabro_run_merge` could not pass their doors from
ANY Ask Fabro session shape — dead letters the registry advertised. The
incident (run 01M8J7ARNM933J51MMYP6962JG, 2026-11-29) proved it from both
sides: the operator's CLI twin (`fabro run mark … merge=parked`) was refused
with `orchestration_not_allowed` under the user principal, and the supervisor
conversation announced a `fabro_run_merge` it could never fire.

## Decision

1. **The supervisor registry carries only tools that pass their doors from
   both session shapes that hold it** — runless (throwaway run id,
   supervisor scope, explicit selectors) and docked full access (the run's
   own token plus the supervisor scope). A grant whose door refuses is a
   dead letter and goes.
2. **The audit matrix is the maintenance contract.** Every future registry
   change re-runs the matrix: tool → door → principal requirement → passes
   runless? → passes docked-develop?
3. **Verdict writes, merges, work-item claims, edits, releases and
   closures are NOT supervisor capabilities.** They authorize the writer
   run's `[run.grants]` (ADR-0052) or the user principal (the human and the
   merger gear own merging; the closing pass closes). The supervisor
   diagnoses, files, creates runs and steers them.
4. **Observation recording belongs to workflow stages** (ADR-0038): an Ask
   Fabro session serves no stage, so `fabro_observation_record` is refused
   by design and never rides the registry.
5. **No operator park door** (deferred decision 2026-11-29): `parked` stays
   a verdict the field's owning writer issues (the adjudicator parks
   `merge`, the merger parks `closable`). The operator escalates by
   commenting on the run's work item or steering the writer gear. Should a
   declared operator park door ever land, it must be ADR-0052-clean — a
   capability plus a declaration, never a workflow slug.

## The audit matrix

Door authorization symbols: `worker+grants` = Principal::Worker plus the
writer run's `[run.grants]` declarations; `supervisor-scope` = the
`agent:supervisor` worker scope the doors read explicitly; `management` =
user or any worker with `agent:run_tools`; `stage` = a workflow stage
session (ADR-0038).

| Tool | Door | Principal | Runless | Docked-develop | Registry |
| --- | --- | --- | --- | --- | --- |
| `fabro_run_events` | run timeline read | management | pass | pass | base pair |
| `fabro_run_get` | run read | management | pass | pass | base pair |
| `fabro_run_create` | run admission | management | pass (parentless) | pass (forces own parent) | kept |
| `fabro_run_search` | run search read | management | pass | pass | kept |
| `fabro_run_queue` | settled worklist read | management | pass | pass | kept |
| `fabro_run_wait` | single-run long-poll | management | pass | pass | kept |
| `fabro_run_gather` | multi-run fan-in | management | pass | pass | kept |
| `fabro_run_interact` | run lifecycle actions | management | pass (user-only actions refused by design) | pass | kept |
| `fabro_blob` | blob page read | worker-identity pattern | pass (explicit run selector) | pass | kept |
| `fabro_run_files` / `fabro_run_file` | run content read | user / worker-self / supervisor-scope + explicit run | pass | pass | kept |
| `fabro_run_diffs` (the checkpoint timeline door behind it) | diff inventory read | user / worker-self / supervisor-scope | pass | pass | kept |
| `fabro_work_list` / `fabro_work_show` | work read doors | supervisor-scope (work#1709) | pass (explicit project) | pass | kept |
| `fabro_work_comments` | work comment read | supervisor-scope | pass | pass | kept |
| `fabro_work_radius` | closure-radius read | supervisor-scope | pass | pass | kept |
| `fabro_work_create` | work filing write | supervisor-scope | pass (explicit project) | pass | kept |
| `fabro_observation_feed` / `fabro_observation_list` | observation reads | management | pass | pass | kept |
| `fabro_session_search` / `fabro_session_read` | session archaeology | supervisor-scope | pass | pass | kept |
| `fabro_run_mark` | verdict write door | worker+grants `verdict_fields` | REFUSED (throwaway id: no projection) | REFUSED (develop declares none) | **removed** |
| `fabro_run_merge` | merge door | worker+grants `merge` | REFUSED | REFUSED | **removed** |
| `fabro_work_close` | work close door | worker+grants `work_item_close` + closable verdict | REFUSED | REFUSED | **removed** |
| `fabro_work_next` | claim door | worker, claim pinned to token run | REFUSED (no own run; foreign runId refused) | pass (own run) | **removed** (dead from the runless shape) |
| `fabro_work_update` | item edit | worker, claim held by token run | REFUSED (throwaway run holds no claim) | pass (own claim) | **removed** (dead from the runless shape) |
| `fabro_work_release` | claim release | worker, claim bound to token run | REFUSED (no claims of the throwaway run) | pass (own claim) | **removed** (dead from the runless shape) |
| `fabro_observation_record` | stage recorder | stage (ADR-0038) | REFUSED (no stage) | REFUSED (no stage) | **removed** |
| `fabro_observation_manage` | triage door | worker+grants `observation_triage` | REFUSED | REFUSED | never granted — correct |
| `fabro_run_push_resolution` | resolve push door | worker+grants `resolve_push` | REFUSED | REFUSED | never granted — correct |
| `fabro_run_set_title` | title write | stage session | n/a | n/a | never granted — correct |

The claim-bound trio (`work_next`/`work_update`/`work_release`) passes from
the DOCKED shape only; since the registry is one list granted to both
shapes, a runless dead letter still violates the no-dead-letters rule, and
a supervisor claiming under its throwaway run id would strand the claim on
a run that never exists. The run's own stage agents keep the trio through
the stage registry; the operator keeps the user-principal CLI.

Amended 2026-11-29 (denkhaus/work#1760): the run-diff read doors — the
checkpoint timeline door behind `fabro_run_diffs` and the per-file
`fabro_run_file` / `fabro_run_files` doors it drives — learned the
run-self case. A worker token whose bound run id equals the target run's
id reads that run's OWN diff inventory without the supervisor capability
(the reviewer seat's case; the operator approval is recorded on the
item). The matrix rows above carry the three-actor posture (user /
worker-self / supervisor-scope); cross-run reads keep the supervisor
requirement, and the session-archaeology doors stay supervisor-only.
Before the amendment the rows above claimed these doors passed from the
supervisor shapes but named the wrong principal requirement — a plain
run worker was refused with `worker_supervisor_scope_required` on its
own run, which the run 01M8J7ARNM933J51MMYP6962JG incident proved.

Amended 2026-12-12 (ADR-0061 decision 3, landed — PRs #958–#965): the
fields remain projections; the mark door is their single validated
writer, and the non-gear-principal rule above now reads: every
principal flows the guarded door, which enforces the transition table
(`fabro_types::verdict_grammar`).

## Consequences

- `ASK_FABRO_SUPERVISOR_RUN_TOOL_NAMES` (`handler/sessions.rs`) loses
  `run_mark`, `run_merge`, `work_next`, `work_close`, `work_update`,
  `work_release`, `observation_record`. The fork pin
  `fork_ask_supervisor_tests.rs` asserts the absence.
- The supervisor prompt template drops the merge soft-confirm mandate
  (nothing left to mandate) and the advertised verb lists; the general
  confirm-before-irreversible-action discipline stays for
  `fabro_run_create`.
- ADR-0046's registry list and countermeasure sentence say the audited
  reality; the glossary's "Orchestration fields" no longer calls `parked`
  an operator escalation (no door lets one write it).
- The merge door's doc comment says the ADR-0052 truth: the writer's
  workflow declares `merge = true` under `[run.grants]` — the declaration
  is the allowlist, no workflow slug is known to the engine.
- A future capability the supervisor should hold is added by the same
  audit: name the door, the principal it demands, and both session shapes
  it must pass — or the grant does not land.
