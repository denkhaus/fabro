-- Bench roundtrip filings (denkhaus/work#2023, 2026-12-10): the registry
-- of work items a BENCH-ORIGINATED run filed through the worker create
-- door. The workbench proof-ensure drives the probe roundtrip
-- (create -> show -> update -> close) against the production tracker
-- (project fabro-proof); PR #843 suppressed bench-originated FILINGS at
-- the observation feed, but the item-CREATION path is unsuppressed, and
-- an aborted probe leaves its roundtrip item open in the production
-- forge forever.
--
-- This table is the sweep's worklist, not a mirror: the worker create
-- door records one row per item a bench-labeled run files (idempotent —
-- the pair dedupes at the row); the work reconciler closes the row's
-- item once its run is terminal (pass or fail — any terminal status)
-- and marks the row swept. Non-bench runs never file rows here, so
-- production filings are untouched and the table stays bench-only.
--
-- No backfill: rows exist only from the create door onward. Permanent
-- schema (bench lifecycle state, not a compatibility shim).

CREATE TABLE work_run_filed_items (
    project_id  TEXT NOT NULL REFERENCES work_projects(project_id),
    item_key    TEXT NOT NULL,
    run_id      TEXT NOT NULL,
    filed_at_ms INTEGER NOT NULL,
    -- NULL until the reconciler's sweep settled the row (closed the
    -- item, found it already closed, or dismissed a non-bench run).
    swept_at_ms INTEGER,
    PRIMARY KEY (project_id, item_key, run_id)
);

-- The sweep's scan: every unswept row of one project.
CREATE INDEX work_run_filed_items_unswept
    ON work_run_filed_items(project_id, swept_at_ms);
