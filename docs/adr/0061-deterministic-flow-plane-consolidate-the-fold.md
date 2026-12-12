# ADR-0061: The deterministic flow plane — consolidate the fold, gate admission, guard the verdict door

- Status: Accepted, and LANDED — the wave merged the same day
  (2026-12-12, PRs #958/#960/#961/#962/#963/#964/#965: work#2165,
  work#2167, work#2168, work#2169, work#2171, work#2172), and the
  glossary carries decisions 2/3/4/5 as present-tense facts. Honest
  residuals that did NOT land: the auto-reaper (decision 6 —
  explicitly DEFERRED, the operator remains the only reaper), the
  crate-extraction re-grill (decision 1's open question, awaiting one
  clean week of line data), the inline amendment notes in
  ADR-0039/0045/0054 (decision 8 — still outstanding), and work#2174
  (two more doors — the deletion blockers and the pool-walk open-PR
  filter — still read the runs-row summary copy; work#2167 fixed only
  the merger-worklist reader).
- Date: 2026-12-12
- Deciders: user + agent (grill-with-docs session, second-opinion
  review pass, operator disposition 2026-12-12)
- Related: ADR-0032 (claim ledger), ADR-0039 (orchestration fields,
  adjudicator/merger gears), ADR-0044 (triager — unchanged), ADR-0045
  (park population), ADR-0052 (engine knows no project workflow —
  holds; `when_empty` admission stays declarative), ADR-0054 (park
  write doors), ADR-0057 (deletion is an operator action — the
  auto-reaper question is EXPLICITLY DEFERRED, see decision 6),
  ADR-0059-blocked-by-edges (blocked-by edges in the work store),
  ADR-0060 (automation health — the liveness vehicle for the
  reconciler's passes), work#1555 (the acceptance fold), work#1457
  (the hold seam), work#2115/#2125 (pool re-admission)

## Context

The develop lane deadlocked 2026-12-10 → 12-11 behind one
`awaiting_merge` claim (run `01M9H1T7SET…`, work#2054, PR #936):
seventy-nine develop laps parked with ZERO work done, the
adjudicator churned the same packets every pass and failed on its
node firing budget mid-sweep, and the deadlock ended only when the
OPERATOR merged PR #936 by hand (mergedBy `denkhaus`,
2026-12-11T19:14:39Z). The 2-hour `awaiting_merge_stalled`
escalation fired at its first tick only AFTER the 2026-12-11 deploy —
the actor for this shape was deploy-gated.

A second-opinion review (2026-12-12) found this ADR's first draft
misdescribed the starting point, and the review is adopted here as
the factual basis: the repo ALREADY has a deterministic flow plane,
with one home per mechanism —

- the **acceptance fold** (`lib/components/fabro-work/src/acceptance.rs`,
  work#1555): nine derived item states over tracker + claims +
  verdicts + PR state, deliberately NEVER STORED;
- the **claim hold seam** (`fabro-work/src/hold.rs`, work#1457):
  the one home answering "does this claim hold, and what releases
  it";
- the **work reconciler**
  (`lib/apps/fabro-server/src/server/work_reconciler.rs`): a 30 s
  deterministic server pass that releases, lands and heals claims;
- **declarative fire-time admission** (`[[schedule.when_empty]]`,
  ADR-0052 decision 3) and the **grant walk** with its guard layers
  (`server/handler/work/claims.rs`);
- the **claim ledger** (ADR-0032) as the assignment authority.

The named root causes of the incident, against that plane:

1. **The admission predicate is split.** `read_claim_pool`
   (`server/schedule_when_empty.rs`) excludes only actively claimed
   items; the grant walk additionally applies backpressure,
   blocked-by edges, hold pins, prior-claim locks and stale-basis.
   When listing and granting disagree, a doomed lap fires every tick,
   parks, and files a painpoint: the 79-park storm.
2. **A run carrying live merge debt can have no worklist and no
   actor.** The starved run was terminal, PR open, claim in
   `awaiting_merge`, verdict settled, in NEITHER adjudication queue —
   on the current build, which contradicts the hold seam's and pool
   re-admission's own contract. Until the escalation shipped (the
   2026-12-11 build), nothing in the deterministic plane acted on
   this shape. RED-OPEN sub-question (must be root-caused before any
   backlog disposition beyond the manual merge): which settled-verdict
   arm excluded the run, and why the reconciler's arms did not fire —
   the tracker-unavailable `continue`
   (`work_reconciler.rs:289–300`) skipping the WHOLE project pass,
   release arms included, is the prime suspect for forge-pressure
   windows.
3. **Verdict writes are last-write-wins.** No door validates a
   proposed verdict against the fold: a refused verdict ejects a run
   from every worklist while its claim still holds, with no legal way
   back (the class work#2115/#2125 partially repaired).
4. **The adjudicator's LLM writes mechanical verdicts and never
   converges.** Unsettled packets re-enter every pass; the internal
   adjudicate/settle loop burns its firing budget and dies mid-sweep.

The second opinion also recorded the meta-failure that produced the
first draft: the context was written from the failure surface and the
adjudicator's own observations without interrogating the
deterministic substrates beneath — a consolidation was priced as a
creation (new crate, backlog sweep, big-bang cutover). This rewrite
corrects that.

## Decisions

### 1. The fold is the kernel; no new crate today

The deterministic flow plane exists; the work is consolidation.
`fabro-flow` as a separate crate is NOT built now. The shared logic
lands in `fabro-work` (predicate, guard) and the existing server
homes (reconciler, mark door). Whether the plane deserves crate
extraction is re-grilled after one clean week of line data, with
evidence.

### 2. One shared admission predicate

`fabro-work` grows one function — "is any item in this lane grantable
right now?" — consumed by BOTH the `when_empty` worklist read
(`read_claim_pool`) and the grant walk. The fire-time check learns
what the grant-time check knows. Doomed laps become unrepresentable:
a run that never worked cannot exist. The develop workflow's
`blocked_park` pass-through node loses its zero-work callers, and the
`WorkNextResult` blocked description (the park-route teaching, exact
tool description contract) is rewritten in the same change.

### 3. The verdict mark door becomes a transition guard

The mark door validates a proposed verdict against the acceptance
fold and REFUSES illegal writes instead of overwriting (refused with
a live open-PR claim, verified over landed, second marks polluting
the record stream). Illegal-writes-rejected replaces last-write-wins
at the door. The orchestration fields remain what they already are —
projections over the fold — and gain no new writer.

### 4. The totality invariant is a red-first test

The completeness invariant, expressed against today's fold and pinned
as a test that is RED on the current tree (it encodes root cause 2):

- every live claim has `hold_reason() == Some` with a named
  releaser;
- every terminal run with an open PR is reachable by at least one
  declared worklist;
- every reachable (fold state, event) pair has a table entry.

Fixing what the red test exposes was the starvation fix, and the
fixes landed with the wave: the verdict-first release fires IN ONE
PASS (work#2168 clause 1), the reconciler's tracker-unavailable gate
no longer skips tracker-independent release arms (work#2167 —
store-side arms run with the forge dark, tracker-dependent arms count
their skips against the report), and the adjudicate/settle loop ends
deterministically (work#2165).

### 5. The adjudicator shrinks to content judgment

Mechanical classes (zero-work parks, already-landed-by-commit,
staleness escalation) move to the deterministic plane (decision 2's
predicate, the reconciler's arms, the `awaiting_merge_stalled`
escalation the 2026-12-11 build shipped). The adjudicator's LLM pass
becomes a recommendation-giver for content verdicts; its packet
batch, settle loop and mechanical refuse arms retire workflow-side.

### 6. The auto-reaper is DEFERRED, not decided

Whether the kernel plane may call the delete door itself (the
"reference-obligation" policy of the first draft) is explicitly
deferred to the kernel re-grill. ADR-0057 stays untouched: the
operator remains the only reaper. The blocked backlog drains through
the EXISTING doors (archive dispositions, batch delete on deletable
runs — mechanical commands, no judgment).

### 7. Landing gates and metric

The totality test must go red → green BEFORE deploy. Success is
measured on NEW flow only, never on the swept backlog: zero-work
parks per day = 0, starved claims (awaiting_merge past bound without
an actor) = 0, merge latency p50/p95 on new runs, blocked count
falling without operator action. Kernel-plane liveness (reconciler
pass age, escalation tick age) surfaces through the ADR-0060 health
shape so a silent wedge alarms instead of reading ok.

### 8. Supersession discipline

Nothing superseded anything until the code landed, and the code
landed (2026-12-12): the glossary now carries decisions 2/3/5 as
present-tense facts. The planned inline amendment notes in ADR-0039
(verdict-authorship split), ADR-0045 (park population) and ADR-0054
(door wording) did NOT ride the wave and remain outstanding — the old
ADRs stand unamended until those notes land.

## Consequences

- The failure classes become unrepresentable by PROOF (the total
  table, the shared predicate) rather than by supervision — the
  second opinion's reading of "radical": the invariant is the
  radical move, an order of magnitude smaller than a new authority.
- Rollback is a redeploy: no stored item state is added (the fold
  stays derived, never stored — work#1555's principle holds), so
  there is nothing to migrate and no cutover window.
- The escalate/land path the 2026-12-11 build shipped
  (`awaiting_merge_stalled`, 2 h bound) is the seed of the
  staleness actor; its bounds become declarations, not prose.
- The 79-park backlog resolves through the existing doors. The
  RED-OPEN root-cause question of root cause 2 CLOSED: the
  tracker-unavailable gate WAS skipping whole project passes (release
  arms included) and the verdict-first releaser deferred to a second
  pass behind that gate — the 2026-12-10 pileup held live claims ~36 h
  past their verdicts (work#2167/#2168). The fixes landed (PRs
  #962/#964); the runs-row summary-copy staleness at two further doors
  stays open as work#2174, tracked before any backlog
  mass-disposition.
- The gears are still DISABLED at this writing (operator pause;
  verified 2026-12-12 via `fabro automations status`: enabled=false on
  all five). The pause is the CORRECT response to a
  line whose fire-time predicate keeps producing doomed laps — the
  manual stand-in for decision 2's automatic gate, not an incident
  symptom (`disabled` is the authoritative quiet cause; `drift`
  would be the defect reading). Re-enabling happens after the
  landing gates pass, gear by gear, with supervised laps.
