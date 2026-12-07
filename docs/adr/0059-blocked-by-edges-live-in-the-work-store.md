# ADR-0059: Blocked-By edges live in the work store

- Status: Accepted
- Date: 2026-12-07
- Deciders: operator (HITL grill 2026-12-07) + agent (storage grill)
- Related: ADR-0032 (work projects, the claim ledger), ADR-0038
  (observation records, the closure radius), ADR-0050 (the
  materialized tracker view), denkhaus/work#1682 (the item)

## Context

The tracker had no native dependency edges: "blocked by" lived as
`Blocked-By: <key, …>` body-trailer lines. Nothing enforced them,
nothing listed them, and a claim or close door could not see them — a
blocked item burned a full lap on the line before a human noticed
(work#1679/#1680 blocked on #1678, 2026-11-25).

Both implemented tracker providers now offer native dependency edges
(GitHub's REST `blocked_by` since 2025-08-21, Forgejo's dependencies
API), so where the edges LIVE is a real fork: tracker-native (the
forge holds the truth) or fabro-side (the work store holds the truth).

The operator answered the enforcement questions in the HITL grill of
2026-12-07; the storage grill settled the architecture the same day.

## Decisions

### 1. Stage 1: the work store is the operating truth

Edges live in the `work_item_edges` side table of fabro's database,
keyed `(project_id, blocked_key, blocking_key)` — assignment state
fabro owns, like the operator lock, the claim ledger and the triage
decisions (the precedent family). The forge never sees a fabro-side
edge. Four reasons the store wins over tracker-native edges:

- **Quota.** Enforcement reads edges on every pool pass and every
  grant; reading them from the forge would spend API budget on the
  hottest paths of the line. The store reads locally, for free.
- **Uniform semantics.** GitHub's edge model, Forgejo's edge model and
  the historical body trailers differ in shape and capability. One
  table gives every project the same semantics regardless of provider.
- **The Forgejo close divergence.** Forgejo's native dependencies
  CLOSE-block, which contradicts the enforcement decision below
  (claim-only). Reconciling that divergence is explicit stage-2 work,
  not an accident of the provider a project happens to use.
- **Enforcement needs the edge at claim time.** The claim pool and the
  grant door are fabro doors; they must answer "is this blocked?"
  without a forge round-trip and without the forge being the one gate.

### 2. Enforcement is hard on claim only

While any blocker is OPEN, the claim pool skips the item and the grant
door refuses it (`claim_blocked_by_open`, naming the blockers). The
close door stays FREE: ADR-0038's closure-radius machinery already
governs closure, and a second gate would double-gate every landing —
a blocker that itself cannot claim until its own dependency lands
would wedge the chain. A closed blocker makes its edge inert; the
edge is never auto-removed.

### 3. Cycles are refused at creation

An edge that would close a dependency cycle — including a self edge —
is refused at write time with a message naming the walked chain. An
unsatisfiable dependency is a modeling error, not a reportable state;
the store walks the project's edge set before inserting, so the graph
is a DAG by construction.

### 4. The body trailers backfill on refresh

The refresh door (ADR-0050's explicit forge-load door) parses exact
`Blocked-By: <key>` trailer lines from the refreshed items' bodies
into native edges, idempotently — one migration moment, no
split-brain; the trailers are the canonical form this mechanism
replaces. A trailer naming an unknown key or closing a cycle is logged
and skipped, never a refresh failure. `work block`/`unblock` remain
the manual doors.

### 5. v1 edge keys name the project's own tracker repo

The keys are provider-stable (`owner/repo#number`), but a v1 edge only
names items of the block door's project tracker repo. A foreign-repo
key would resolve against the project's own repo by bare number —
silently enforcing against the wrong item — so the write doors refuse
it loudly (400) until the stage-2 foreign-key resolver lands.

### 6. Stage 2: tracker-native adoption, not replacement

The refresh door also ADOPTS native forge edges (GitHub REST
`blocked_by`, Forgejo dependencies API) into the table, so an edge
created in the forge UI becomes enforcement-visible. A write-mirror
(fabro edge → forge edge) is optional and only if the operator wants
tracker-UI visibility. Forgejo's close-blocking divergence is
reconciled by an explicit stage-2 decision before any mirror is
enabled. Same-instance cross-repo edges (fabro ↔ fabro-proof) ride the
stage-2 foreign-key resolver.

## Consequences

- The line stops burning laps on blocked items: the pool skip is the
  enforcement that matters operationally, and it costs no forge quota.
- The edge table is fabro state: it survives tracker round-trips, and
  deleting a work project removes its edges with the project.
- The read surface is derived, never authored by agents: `show`
  renders both directions, `list --blocked`/`--ready` filter them.
- Bodies keep their legacy trailer lines; the refresh reconciles them
  into edges. Nothing enforces the prose form anymore.
- The stage-2 adoption path keeps one truth: adoption feeds the same
  table; no door ever reads forge edges directly.
