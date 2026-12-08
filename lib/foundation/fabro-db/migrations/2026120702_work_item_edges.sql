-- Native Blocked-By dependency edges (denkhaus/work#1682, 2026-12-07):
-- an item-to-item edge saying "the blocked item is not claimable
-- while the blocking item is open" (hard on CLAIM only — the close
-- door stays free, the operator decision of 2026-12-07; ADR-0038's
-- closure radius already governs closure). A side table keyed
-- (project_id, blocked_key, blocking_key), like work_item_locks —
-- the edge is assignment state that lives in fabro's database, NOT
-- tracker content: it survives tracker round-trips and the forge
-- never sees it.
--
-- Consumers: the claim pool (claim_next) skips an item whose OPEN
-- blockers exist and the grant door refuses it; the close door
-- deliberately reads none. `work show` and
-- `work list --blocked/--ready` read the edges back. A closed
-- blocker makes the edge inert: it is never auto-removed.
--
-- Cycles are refused at creation (the store's add walks the edge set
-- before inserting), so the graph is a DAG by construction. No TTL
-- and no removal deadline — permanent schema, operator state.
-- The refresh door backfills this table from exact Blocked-By:
-- body-trailer lines (operator decision 3, the one migration moment);
-- the block verb remains the manual door. v1 keys name the project's
-- own tracker repo; same-instance cross-repo edges land with the
-- stage-2 foreign-key resolver (ADR-0058).

CREATE TABLE work_item_edges (
    project_id    TEXT NOT NULL REFERENCES work_projects(project_id),
    blocked_key   TEXT NOT NULL,
    blocking_key  TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    PRIMARY KEY (project_id, blocked_key, blocking_key)
);
