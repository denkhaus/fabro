-- Native Blocked-By dependency edges (denkhaus/work#1682, 2026-12-07):
-- an item-to-item edge saying "the blocked item is not claimable and
-- not closable while the blocking item is open". A side table keyed
-- (project_id, blocked_key, blocking_key), like work_item_locks —
-- the edge is assignment state that lives in fabro's database, NOT
-- tracker content: it survives tracker round-trips and the forge
-- never sees it. The historical `Blocked-By:` body-trailer form is
-- legacy prose (docs/agents/issue-tracker.md names the new canonical
-- form).
--
-- Consumers: the claim pool (claim_next) skips an item whose OPEN
-- blockers exist, the grant door refuses it, and the close door
-- refuses it (force overrides) — the ADR-0038 closure-radius posture.
-- `work show` and `work list --blocked/--ready` read the edges back.
-- A closed blocker makes the edge inert: it is never auto-removed.
--
-- Cycles are refused at creation (the store's add walks the edge set
-- before inserting), so the graph is a DAG by construction. No TTL
-- and no removal deadline — permanent schema, operator state. No
-- backfill: existing body-trailer lines are adopted by the operator
-- through the block verb (the tracker surface is engine-mediated, so
-- an in-repo backfill cannot reach it).

CREATE TABLE work_item_edges (
    project_id    TEXT NOT NULL REFERENCES work_projects(project_id),
    blocked_key   TEXT NOT NULL,
    blocking_key  TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    PRIMARY KEY (project_id, blocked_key, blocking_key)
);
