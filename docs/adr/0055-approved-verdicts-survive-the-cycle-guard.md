# ADR-0055: Approved verdicts survive the cycle guard

- Status: Accepted
- Date: 2026-11-29
- Deciders: user + agent (run-recovery grilling session)
- Related: ADR-0039 (develop graph), ADR-0052 (declarations, no slugs),
  work#1057 (documented tie-break), work#1735 (incident item),
  work#803/#1586/#822/#845 (guard and classification history)

## Context

Run 01M8J7ARNM933J51MMYP6962JG (develop, work#1521) ended `soft_stop` with
the label of an edge that never fired, although the reviewer approved and the
engine itself concluded success. At reviewer generation 3 BOTH the
Approved→reporter edge and the cycle-guard edge
(`nodes.reviewer.generation >= 3`) were satisfied. The attractor frontend
lowers condition edges into one tier and picks with
`HighestWeightThenLexical` (vendor/petri,
crates/attractor/frontend/src/lower/routing.rs:240–321): equal weight (the
default 0) goes to the lexically smallest target, and "exit" < "reporter".
That tie-break is deliberate — it is what lets a genuine deadlock exit win
(work#1057). The terminal fold then misclassified the run:
`fork_exit_kinds` keys kinds and labels by `(from, to)`, so the two parallel
`reviewer -> exit` kind-edges (deadlock guard, soft failed) collapse onto one
key and the last-in-source entry classified a run that actually left through
the other edge; the sole-route rule (fabro-843d) only checks plain siblings,
not kind siblings. The condition grammar has single comparisons only — no
`and` (#1057) — so the guard cannot be narrowed in place.

## Decision

1. **The declared lever is the edge weight attribute, not new routing
   semantics.** `weight` already exists in the DOT dialect and is honored in
   the condition tier. A graph whose verdict-shaped condition arm must not be
   shadowed by a guard arm declares the weight on the verdict arm; develop's
   Approved edge does so first.
2. **Classification reads the edge that actually fired.** The exit
   classifier must classify from the routed edge (`route.applied`) or
   otherwise never take kind/label from an edge whose condition is false —
   parallel kind-edges to one exit must not collide on `(from, to)`.
3. **A graph smoke rule guards the shadow pattern** in the project's
   graph-contract battery, so a future graph edit cannot silently re-arm the
   trap.
4. **A generic precedence semantics in the attractor frontend is deferred**
   to a staged design loop (denkhaus/work#1754), gated on recurrence in other
   graphs, under the constraint that the work#1057 tie-break stays intact and
   no project-workflow meaning enters the engine (ADR-0052).
5. **Red-first**: a probe drives a review cycle to generation 3 with an
   Approved verdict and asserts the reporter runs (probe-06-guards
   precedent), plus a classification pin for a run leaving through the guard
   edge.

## Considered options

- **Engine ranking rule** ("a terminal label arm outranks a generation
  guard") — rejected for now: routing would need to know what a "verdict arm"
  is, semantics leak into the engine, and the intentional deadlock tie-break
  would need special-casing around.
- **Graph restructure only** (the Approved route hops a pass-through node,
  the already_landed_park pattern) — rejected: no engine or attribute change
  at all, but the shadow trap stays armed for every other graph and the
  pattern is unobvious.

## Consequences

Develop's reviewer can no longer discard a terminal approval; the classifier
reports the edge that actually fired; work#1735's close-when is provable
red-first. The generic-engine question stays open by name (work#1754), not
by accident.
