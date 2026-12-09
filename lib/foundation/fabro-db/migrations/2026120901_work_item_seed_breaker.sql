-- The seed-walk circuit breaker (denkhaus/work#1589, fold 2, 2026-12-09):
-- a project whose listing exceeds the walk's page cap (~3000 items) never
-- completes its universe, so before this table every listing re-walked all
-- capped pages against the forge -- silent truncation with the worst quota
-- behavior of the pass-through ADR-0050 replaced. One row per project now
-- records that the seed walk ended capped, and the listing path holds off
-- the forge for a backoff window instead of re-walking on every read.
--
-- `opened_at_ms` is when the capped walk ended. `items_seen` is the walk's
-- refreshed count, the row's diagnostic payload for the skip warning.
-- The breaker is maintained by every walk (the materializing adapter's
-- `walk_and_materialize`): a completed walk clears the row, a capped walk
-- (re)opens it. The explicit refresh door walks regardless -- the operator
-- action is never broken.
--
-- The exactly-cap edge (work#1589): a project with exactly a full page
-- count of items cannot fire the exhaustion signal on its last full page,
-- so it records the breaker like a larger project and never carries a
-- universe. Its listings serve the capped walk's rows and the seed retries
-- after the backoff window.
--
-- Permanent schema (no removal deadline): the breaker is the capped-
-- universe answer ADR-0050's walk design needs, not a compatibility shim.
-- No backfill: every project starts without a breaker row.

CREATE TABLE work_item_seed_breaker (
    project_id    TEXT PRIMARY KEY,
    opened_at_ms  INTEGER NOT NULL,
    items_seen    INTEGER NOT NULL
);
