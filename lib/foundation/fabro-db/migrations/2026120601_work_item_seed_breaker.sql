-- The capped-universe circuit breaker (denkhaus/work#1589, ADR-0050):
-- a project whose forge listing exceeds the seed walk's page budget
-- never completes a universe, and the "universe empty" marker made
-- EVERY listing re-walk the whole budget — worse quota behavior than
-- the pass-through ADR-0050 replaced. `work_item_seed_breaker` holds
-- the timestamp of the last INCOMPLETE seed walk per project: while
-- the breaker holds (the cooldown window), a listing serves the rows
-- the view already holds instead of re-walking the cap. A completed
-- walk clears the row.
--
-- Permanent schema (no removal deadline): the breaker is part of the
-- read-view store ADR-0050 decides on, not a compatibility shim. No
-- backfill: a project records its first incomplete walk at the first
-- listing that exceeds the cap.

CREATE TABLE work_item_seed_breaker (
    project_id       TEXT PRIMARY KEY,
    incomplete_at_ms INTEGER NOT NULL
);
