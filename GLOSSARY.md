# Glossary

The working vocabulary of the work-item tracker (ADR-0032). One term, one
meaning; every entry names where the term lives in code and what it is
confused with.

## Work item

One unit of work a human files and a run eventually closes: a title, a body,
labels, a priority and a state (`open` / `closed`). Content is owned by a
tracker provider (GitHub today), never by the server.

- Key: `item_key`, `<trackerRepo>#<number>` for GitHub — e.g.
  `denkhaus/work#12`. This is what `fabro work show` takes and what the API
  returns as `itemKey`.
- Priority: derived from the `prio:pN` label, default `2`.
- Not a **claim**: an item says what should happen; a claim says who is doing
  it right now. An item outlives every claim on it.

## Claim

The server-owned assignment of one work item to one run, arbitrated in the
claim ledger (ADR-0032 decision 2). High-frequency and conflict-prone, which
is why it never travels through the tracker.

- Unique per `(project, item)` and per run while the claim holds — and
  what holds is `fabro_work::hold_reason`'s answer, not bare
  non-terminality (denkhaus/work#1457): an interview-frozen
  `human_needed` run holds through the park pin, a `blocked(parked)`
  park through ordinary uniqueness (ADR-0045, work#1908); a refused
  merge verdict releases.
- States: `granted` → `active` → `awaiting_merge` → `landed`, plus
  `released` when a run gives the item back.
- Carries the run id, the lane, and the PR url of the run that holds it.
- Not a **label on the item**: a claim is a ledger row. The tracker carries
  at most the visible echo of one (`claimLabelPrefix`, `claimCommentEnabled`).

## Work project

One registered tracker binding: a project id, a provider, a tracker
repository, the label that scopes items to it (`projectLabel`, e.g.
`project:fabro`), the lane→label map, and the per-lane backpressure cap.

- `fabro work` verbs always name it explicitly with `--project <id>`; there
  is no implicit default, so a script line always says which project it
  means.
- Not a **code repository**: `targetRepo` (where the runs work) is an
  optional second field. A project may track work without owning code.

## Lane

A named queue inside a work project (`loop`, `develop`, …). The lane name is
what callers pass (`--lane loop`); the project's `laneLabels` maps it to the
tracker label that marks an item as belonging to that lane
(`lane:loop`). Lane labels are how an item is queued; the lane is also the
unit of backpressure (`backpressureOpenPrCap`).

- Not a **label**: the label is the projection, the lane is the concept. An
  unknown lane name is a hard error, never a silent fallback to a raw label.

## Legacy id

A `.seeds` identifier (`fabro-d5f0`), optionally written `seeds:fabro-d5f0`.
It names an item that lived in `.seeds/issues.jsonl` before the cutover and
now lives on the tracker.

- Accepted by `fabro work show` / `close`, which pass it to the server
  unchanged; the server resolves it through the migration label seam
  (`seeds:<id>` on the tracker item, stage 1a) and returns the item.
- A **transition affordance with a removal deadline**, not a second key: new
  items never get one, and once the migration window closes the seam and the
  acceptance go together. The live proof of that resolution waits for the
  import, which is the step that writes the labels.

## Closure radius

The set of open work items linked to the OBSERVATIONS discovered in a
work item's runs (ADR-0038: the chain is work item ← observation ←
run, carried in fabro's database). A claimed item's closure radius is
empty when every observation-linked work item is closed; the `work
close` verb refuses while the radius is open (an explicit override
names them). Tranche selection prefers closing open radii before
opening new themes — a preference, never a gate.

## Observation (record)

A platform record of what a stage durably observed, persisted per
project/run/stage through the `fabro_observation_record` agent tool.
The genus is the observation (user decision 2026-10-30: an observation
can contain painpoints, never the reverse); its categories are
`painpoint` (friction worth acting on), `note` (context worth
keeping, including the explicit "nothing durable to record" entry;
a note never triggers an agent step: no workflow sweeps notes, so a
follow-on demand is a deferred, never a note, and a note is supplementary
information for a reader who is already acting, ADR-0057),
and `deferred` (follow-on work deliberately postponed;
SUPERSEDES the 2026-10-30 two-category
decision, denkhaus/work#1775: a deferred is a tracked demand, not run
friction — soft in the closure radius like a painpoint, never a
fast-path trigger, triager-disposed). Calling the tool at least once
per agent stage under
`x.observations="required"` is a presence contract — a stage that
never called it is invalid (engine-validated beside the output
schema). Work items link to observation records; the bird's-eye
run-end hook files them, deduping at the link. [The filing sentence is
superseded by ADR-0039: the adjudicator workflow files and closes; the
run-end hook strips.] A record lives and dies with its run (ADR-0048):
deleting the run deletes its records together with their work-item
links, triage decisions and materialized triage state (ADR-0057); a run
tombstone row remains. The durable value of a triage decision is what
the linked work item carries.

## Deletable

A run is deletable when no deletion blocker stands on it (ADR-0057).
The blockers are fixed codes: the run is not terminal, the run waits for
an answer, the run holds a live claim, a record is untriaged or its
filing is blocked, a directly linked item is open or being worked, the
run's pull request is open or unknown, or the run published a branch
without a pull request. Only directly linked items count: every run
protects its own records while a directly linked item is open, and a
later run that works that item protects its reasons in turn. Deleting is
an explicit operator action on a deletable run; the delete door checks
every blocker itself and refuses a blocked run with its codes. An
automatic second caller of the same door (a "reference-obligation"
reaper) was considered in the first ADR-0061 draft and is EXPLICITLY
DEFERRED (ADR-0061 decision 6): the operator remains the only reaper.

## Run retention

Retired (ADR-0057): runs are no longer deleted because of their age —
no record ever dies of age, however old. Archiving takes a run out of
view, settles its observations' triage (the `archived` triage state,
work#1372) and changes nothing else; it is independent of whether the
run is deletable. Distinct from the **sandbox reap**, which removes a
terminal run's sandbox/storage after a much shorter age (hours) while
every run record survives it. What dies when a run is DELETED (the
operator delete door, the only reaper of the observation chain): the
feed rows (the platform records, with the run's whole record set), the
materialized triage states, the observation chain in the work
store — `work_observation_links` and the triage decisions, keyed
run:seq (the split ADR-0038 names: they live in the work store and die
only through the delete door, never with the records' age) — and, since
ADR-0058, the run's published origin branch (branch lifetime = run
lifetime). The basis
references items carry in their BODIES (an item citing `run:seq` as its
evidence) are tracker-side text: they survive the delete and can dangle
by design — the tracker's prose is not the records' keeper.

## Triage state

The derived lifecycle of an observation record over its work-item
links and triage decisions: `untriaged` (no linked item, no decision),
`filed` (at least one linked item open, none with a live claim),
`in_progress` (a linked item open with a live claim), `closed` (EVERY
linked item closed), `reviewed` (a no-filing decision exists and no
link — the triager judged no item needed; a later filing overrides),
`filing_blocked` (a decision exists that could not be filed; after six
hours without a retry the record reads as untriaged again), `archived`
(the recording run is archived — work#1372, Option B: the operator
archive IS a review decision, so EVERY record of an archived run
derives this terminal state at read time; filings and links written
before the archive stay visible beside it). Materialized
since work#1385: a side table holds the derived state for the feed's
filter, and every write to the record re-derives it; a reader of a page
re-resolves the live states of that page. The `archived` state is the
one exception: it never materializes — the feed derives it at read time
from the run's archive overlay (page, total and served state alike, so
the triager sweep's untriaged worklist and its convergence metric never
see a dead run's records), and the side table keeps the record's
pre-archive state untouched.

- Not a **decision recorded on the observation**: the states project
  the linked items' tracker states and the decision row; `closed`
  means the chain ran to its end (a wontfix close closes the painpoint
  too), never that the friction was verified resolved.

## Orchestration fields

The two coupling fields on the run record (ADR-0039), one writer
each: `merge: pending|parked|enabled|refused|verified` (the adjudicator
writes; `verified` — ADR-0039 decision 6, second arm — settles a park
the adjudicator verified against the tree and HOLDS its claim until the
close lands it) and `closable: pending|parked|enabled|refused` (the
merger writes). Dataset fields are the ONLY coupling between the scheduler
gears — no messaging conventions. `parked` is a verdict the field's
owning writer issues (the adjudicator parks `merge`, the merger parks
`closable`): no door lets a non-gear principal — operator, user, or
Ask Fabro session — write it (ADR-0054). The operator escalates by
commenting on the run's work item or steering the writer gear; a
declared operator park door was considered and deferred (ADR-0054).

- Not a **status enum on the item**: the verdict belongs to ONE run;
  an item can carry several runs.
- Not a **bool**: `false` cannot say "refused" apart from "not yet
  decided".
- Not an **unvalidated write slot**: the verdict mark door classifies
  every proposed write against the field's latest verdict — the
  transition table (`fabro_types::verdict_grammar`, work#2172) — and
  refuses a settled field's overwrite with HTTP 409 `verdict_settled`
  (last-write-wins retired, ADR-0061 decision 3, landed 2026-12-12).
  The one legal re-open is the evidence-gated pool-repair flip
  (`merge` from `refused` to `enabled` when the run carries the pool
  re-admission shape, work#2115/#2125); pending and parked fields
  take any write.

## Automation

The platform record that binds a workflow to a cron schedule with an
overlap policy (`on_overlap: skip`): what `POST /api/v1/automations`
creates and the `fabro automations` facade manages (list, pause,
unpause, breaker, fire, status). An automation says WHEN a workflow
runs — it is not the workflow and not the firing component. The
line's automations are the gears; any scheduler-driven workflow can
be one.

## Scheduler

The server component that evaluates every automation's cron schedule
and fires the runs (the automation scheduler). It can wedge while the
HTTP API keeps serving — the gap the `fabro automations status`
fire-drift view and the watchdog exist to cover.

## Adjudicator

The scheduler-driven serial workflow (ADR-0039) that reviews the
observations of all runs one after another, watches the closure
radius, asks the operator for policy decisions (park + resume), marks
`merge` on the run record, and — in its second pass, once the merger
marked `closable` — closes the work item. The ONLY closer; a mechanical
fast path handles the trivial case without an LLM call. The ADR-0061
shrink to content judgment LANDED (2026-12-12, work#2171): the
mechanical classes live in the deterministic flow plane (zero-work
parks are unrepresentable since work#2169 and never reach a packet,
an already-landed run parks LLM-free and settles deterministically,
work#2165), and the LLM pass judges only content — refusal is a
judgment with evidence, never a shape classification. Its verdict
writes are disposed by rule (the mark door's transition table), but
the pass still AUTHORS content verdicts: decision 5's full
recommendation-giver split — proposals only, another authority
deciding — is PLANNED, not landed. Painpoint
filings are NOT its work (ADR-0044): the triager owns every painpoint's
disposition globally; the adjudicator reads painpoints as VERDICT
input (the lane-drained tranche-demand filing is the one routed
exception).

- Not the **revisor** (retired, ADR-0038): the revisor filed from
  journal prose; the adjudicator reads observation records and
  orchestration fields.
- Not the **reviewer** (a stage inside the develop run judging the
  diff): the adjudicator judges the RUN and its aftermath.
- Not the **triager** (ADR-0044): the triager judges RECORDS (every
  painpoint's disposition, any workflow); the adjudicator judges RUNS
  (the merge verdict, the close).

## Verdict-authorized close

The close authority over claimed work items: an item closes only when
its claim settled under `merge: verified` (an adjudicated park) or
`closable: enabled` (an integrated pull request). The line certifies
landed work; the manager's hand never closes.

## Triager

The scheduler-driven workflow (ADR-0044) that owns GLOBAL painpoint
triage: its sweep reads the observation feed's `untriaged` painpoints
(feed-driven, workflow-agnostic — no verdict semantics needed), and its
agent pass disposes each one — files a linked work item (filing IS
linking), links an already-filed item (dedupe at the link), or records
a `no_filing` decision (the record then reads `reviewed`). Never
verdicts, never merges, never closes: triage is its whole jurisdiction.
The manage door's allowlist keys on its workflow slug.

- Not the **adjudicator**: the triager judges records; the adjudicator
  judges runs (and closes).
- Not the **revisor** (retired, ADR-0038): the revisor read journal
  prose; the triager reads observation records and writes keyed
  decisions through the manage door.

## Merger

The scheduler-driven workflow (ADR-0039) that integrates every
merge-enabled run of a repo/project — serializes, merges, resolves
conflicts — and marks `closable` on the run record. Owns technical
integration, never the content verdict; parks (operator escalation)
on unresolvable conflicts.

## Resolve door

The merger's settle path for parked runs and conflicts: it merges
conflict unions through a resolved write, archives settled parks, and
writes closable verdicts. The line's door — the manager's hands stay
off it.

## Drain

The line's own reduction of its blocked board: parked runs settle
through the resolve door, their underlying work items close through
the verdict-authorized close, and the freed claims release. The line
manager watches the drain's rate and escalates stalls; it never drains
by hand.

## Flow kernel

The name for the DETERMINISTIC FLOW PLANE that already exists — the
acceptance fold, the claim hold seam, the work reconciler, the
declarative fire-time admission and the grant walk (ADR-0061:
consolidation, not a new component). Agents and gears read this
plane's derived state and propose transitions through its doors;
mechanical classes never reach an LLM. Not a **gear** (not
scheduled), not a **workflow**. Whether the plane is extracted into
its own crate is an open re-grill (ADR-0061 decision 1); the shared
admission predicate (work#2169), the verdict-door transition guard
(work#2172) and the totality invariant (work#2168) LANDED with the
ADR-0061 wave on 2026-12-12.

## Item acceptance state

The derived lifecycle the acceptance fold computes per work item
(work#1555, nine states from `NoClaimOpenItem` to `LandedClosed`),
folded over tracker state, claims, verdicts and PR state — NEVER
STORED (ADR-0061 keeps this principle; a stored item-carried
lifecycle was considered and rejected). Runs are ephemeral
executions a claim references; a verdict is an input to the fold,
not a persistent owner of item state.

- Not a **run status**: the run's lifecycle (starting → running →
  terminal) is the engine's, orthogonal to the item's.
- Not the **orchestration fields**: those are projections feeding
  the fold, not the state itself.

## Reporter

The develop run's facts-only final stage (ADR-0039): reports patch
visibility and Dockerfile touches as observation records. Supersedes
the closeout — the name retires with the close authority, because the
run never closes its own item. Landed with the stage-G cutover
(2026-11-06): the closeout's park gate, marker sweeps, and claim-bound
close retired; the residuals, deferred actions, and EXEMPTION arms
ride painpoint observation records to the adjudicator's agent pass
(their filer), and reviewer residuals record as painpoints too.


## human_needed

A terminal run status (work#1072) that since the work#1908 flip names
THE INTERVIEW: the run stopped on a formulated question with options
(the interview door froze it here) and waits for the operator's
answer. The answer resumes the SAME run — the question's close is the
one outbound transition the freeze allows (`HumanNeeded → Running`,
the work#1908 matrix arm); every late verdict stays refused
(work#1194's divergence machinery). The run boards in the human_needed
column — the column the operator reads to answer, with "Answer
Question" on the card. Not a **failure**: a question is not a fault
(the breaker never counts it). Not a **park**: a park is the
"not in order" signal (see Park).

## Park

The "something is not in order" park (work#1908 flip, ADR-0045's
population): a deadlock exit or escalation lands the run as
`Blocked { Parked }` in the blocked column — non-terminal, its
work-item claim holds through ordinary uniqueness, the dispositions
(retry, retry on latest, archive) are the way out, and the retry is a
fresh lap (the worker has finished). The verdict bar and the card's
cause (the exit edge's label, work#1418) carry the why. Before the
flip the park froze the run terminal at `human_needed`; wire history
keeps those old shapes (accepted, work#1908). A park holds no
capacity (work#2072): `counts_toward_scheduler_capacity` counts only
`Starting | Running | Paused`, so a parked run never consumes a
`max_concurrent_runs` slot — capacity divides compute power, and a
park's worker has concluded; a resumed park re-enters the queue like
any runnable run. ADR-0061's reservation of the park for disorder
discovered during real work LANDED (2026-12-12, work#2169): the
fire-time pool read walks each lane through the SAME grant guards the
claim door applies — operator locks, blocked-by edges, live-claim
holds, prior-claim chain locks, stale-basis — so a lane whose every
free item fails a grant guard reads as empty, the scheduler idles
instead of firing a doomed lap, and a run that never worked is
unrepresentable: "nothing to do" reads as scheduler idle, never as a
park.

## Soft stop

The first-strike soft-stop park (work#1995, operator grill 2026-12-06,
ADR-0045 amendment): a soft exit — `x.kind="soft"` over a
success-shaped finish, the "infrastructure could not finish" class —
parks the run as `Blocked { SoftStop }` in the blocked column, NEVER
as `failed(soft_stop)`. A retry only self-heals when it can change the
outcome; where the same situation re-enters deterministically the
release-and-reclaim effect of a terminal failure was the wall-running
machine itself (the live treadmill: run 01M95Q192XN399QK495Y8F28E6
on work#1542). The park pins the claim (the item never re-enters the
pool while parked); the park card's cause (the exit edge's label,
work#1418) plus the dispositions (retry, archive, fix-forward) are the
attention vehicle — the retry is a fresh lap. No breaker strike: the
park is non-terminal; gear-wedge visibility for soft-stop storms rides
the automation health facility (work#1931). Not a **failure**: the
`failed(soft_stop)` wire shape is a legacy deserialization-only value.
Not the **Park**: the park is the deadlock family's "not in order"
signal; the soft stop is the infra-hiccup family's "needs a human
reading the reason" signal — both non-terminal, same dispositions.

## Interview

The question flow: a run's stage asks the operator a formulated
question with options (Petri's question machinery), the projection
freezes the run at `human_needed`, the answer travels through the
interview-answer endpoint to the engine, and the question's close
resumes the run where it stopped. The board card carries the question
text and "Answer Question"; the detail pane renders the options.

## Quiet cause

The one server-side classification of "why is the schedule quiet?"
(denkhaus/work#1459): held (the provider-window gate is holding fires),
held_by_lap (a non-terminal lap holds the slots — they fold into the
work#1435 overlap holdover, and the work#2064 overlap-held skip record
names the holding run in `held_by_run`), breaker (the trigger's breaker
tripped), last_error (the automation
recorded a scheduler error), idle (a fresh slot skip on the workflow's
declared fire condition), drift_lag (the silent stall — no success, no
attempt, no fresh skip within the tick window), drift (fires attempted
but not succeeding), or disabled (the pause is authoritative). Computed
once where the trigger facts meet the run history, stamped on every
schedule trigger of the automations read model as `quiet_cause`, and
consumed by the CLI's drift flags, the watchdog gear and the scheduler's
lag watchdog instead of each re-deriving it. Known causes suppress the
drift arms: a held line is never read as a stall. The tick-window (3x
the cron interval) is the door's parameter
(`fabro_automation::quiet_cause::TICK_WINDOW_INTERVALS`), the GLOSSARY's
former prose constant.

## Watchdog

The scheduler-driven dead-man watch (ADR-0039 stage F): an LLM-free
workflow on its own hourly tick that reads every gear's quiet-cause
verdict through the automations read door and ALARMS by failing its own
run — the Slack lifecycle notification carries the alarm. A gear stalls
when its automation is ENABLED and its schedule trigger's quiet cause is
`drift_lag` (neither a completed pass nor a fresh slot skip sits within
the tick window — the quiet-cause door's parameter, 3x the tick
interval): an idle-skipping gear is healthy, a silent one is not. A
disabled gear stays silent: the user
pause is authoritative. Nothing watches the watchdog — its automation
row and `fabro ps -a --workflow watchdog` carry the meta-stall
visibility.

## Gear
A scheduler-driven workflow with its own cron tick and `on_overlap: skip`.
Gears of one project are coupled ONLY through the orchestration fields; the
engine knows no gear by name. When a scheduled fire is skipped and what a
gear's runs may write are declared in the gear's workflow definition. The
watchdog watches the gears but is not a gear itself. A gear IS an automation:
the word names the role in a project, not a different mechanism. Developing
Fabro with its own gears is dogfooding and never a reason for the engine to
name a gear (ADR-0052).

## Wedge

Incident vocabulary (denkhaus/work#1143): a component stuck alive —
it stops doing its work while every health signal still reads ok, and
a restart heals it. Named after the scheduler wedge of the fork.30
window: scheduler ticks AND the log pipeline stopped together while
the HTTP API kept answering. Not a crash (no error path fires), not a
pause (nobody paused anything) — the discriminating signal is silence
against an ENABLED schedule.

## Line health

The deterministic flow plane's health surface (ADR-0061 decision 7,
denkhaus/work#2170). Two halves, one read door (`GET /system/line-health`):

- **Flow-plane liveness**: the work reconciler's pass-age verdict in
  the ADR-0060 alarm shape — `healthy` (a pass within the declared
  window), `grace` (fresh startup, no pass yet), `stalled` (no pass
  within the window: the wedge reading ok is the failure class). One
  WARN event plus exactly ONE aggregated Slack notification per
  episode, latched per component, re-armed on recovery. The thresholds
  are declared in `[server.flow_plane]` with defaults derived from the
  reconciler's own constants (the pass interval and the boot delay).
  The `awaiting_merge_stalled` escalation rides INSIDE the reconciler
  pass, so the pass-age verdict covers it — there is no second
  escalation liveness.
- **Landing-gate metrics**, on NEW flow only (a swept backlog never
  moves them): `zero_work_parks_24h` (runs parked in the window whose
  run claimed no item — post-#2169 it reads 0, the metric keeps it
  there), `starved_claims` (awaiting_merge claims past the escalation
  bound still unresolved), `merge_latency_p50_p95_hours` (PR created →
  PR merged on runs whose PR merged in the trailing 24 h), and
  `blocked_count` (the blocked column's current size). Computed
  server-side from the existing tables — no new state.

## Workflow version

The immutable package of one workflow — the entrypoint graph, its
prompts, and every referenced file (imports, child workflows, the goal) —
registered through the workflow-versions API and stored content-addressed.

- Key: `workflow_version_id`; a run's spec names the exact version it
  admitted (`fabro inspect` shows it).
- Same content → same id. Any change to graph, prompts, or referenced
  files → a new version. A platform release does NOT move a version: the
  id addresses workflow content only.
- Not a **checkout**: the version is the workflow's own content; the
  checkout is the repository state the run works on.

## Environment image

The image an environment names for its sandboxes — either a finished
reference it pulls, or a Dockerfile it builds from at scope
acquisition (ADR-0042). One concept, two sources; the environment
declaration says which.

- Not a **runner image** (petri's term): the upstream base images the
  engine's own execution starts from, pinned in petri (`RUNNER_PIN`).
  An environment image is what a project's environment asks for.

## Toolchain image

The environment image a project declares for running its own
workflows: the tools and warm build layers its stages rely on, built
from the repository's own checkout at run initialization
(ADR-0042). For the fabro line: the repo-declared environment image
carrying the gate toolset, cooked dependency layers, and the fabro CLI
compiled from the checkout.

- Not **parity-pinned** (retired, ADR-0042): the old server-managed
  toolchain environment frozen to the deployed server's sha. The
  version now follows the checkout; the client-server seam is checked
  at the run channel instead.

## Run channel

The per-run capability path between a sandbox and the serving
platform: the platform serves its router on a socket that belongs to
one run, the sandbox reaches it through that run's mount, and every
request rides the run's principal through a per-spawn handshake token
(ADR-0035). The client-server compatibility seam lives here — checked
against a compile-time floor at connect, not frozen by version pins
(ADR-0042).

- Not the **work facade**: the work channel is how stage scripts CALL
  `fabro work` verbs; the run channel is the transport underneath.

## Supervisor

The full-access operating mode of the Ask Fabro agent (ADR-0046): global
context over runs, observations and work items, with the full run-tool
registry (including `run_mark`, `run_merge`, `run_create`, `work_close`)
available for countermeasures. Reached through the docked run chat, the
global chat page, or `fabro ask --capability full`.

- Not the **controlling session**: the session is the human-side agent
  driving the CLI; the supervisor is the productized in-product partner.
- Not the **run-local read-only chat**: that is Ask Fabro's default
  mode; the supervisor mode is an explicit per-session operator grant.

## Capability control

The per-session, server-enforced switch between Ask Fabro's read-only
default and supervisor (full access) mode (ADR-0046). Flipping requires
the authenticated principal, persists for the session, and lands an
auditable `run.session.capability_changed` event in the session log
(through RunSessionEventStore, so runless sessions work); a platform
record mirrors onto the run stream only when the session is
run-anchored. The CLI performs the same flip via
`fabro ask --capability full`.

- Not a **role model**: today's production reality is a single
  operator; graded tiers, if fabro ever becomes multi-user, ride the
  existing token scope machinery.
- Not a **client toggle**: the tool policy enforces the mode
  server-side; a UI switch alone would be decoration.
- Not the **capability channel**: the codebase already says
  "capability channel" for the ADR-0035 run-channel socket — the
  per-run transport between a sandbox and the platform. The capability
  control is a DIFFERENT concept: the per-session tool-policy switch
  between Ask Fabro's read-only default and supervisor mode.

## Status split

Incident vocabulary (denkhaus/work#822/#845 family, run
01M8J7ARNM933J51MMYP6962JG): the run's conclusion record reads
`succeeded` while the terminal fold reads `failed` — the engine finished
green, the fold classified red. Engine terminal events and the Slack
notification say success; the UI and the queue say failure.

- Not a **reviewer rejection**: in the naming incident the reviewer
  approved; the fold carried the label of an edge that never fired.
- Not **human_needed**: the run is terminal-failed, not frozen on a
  question.

