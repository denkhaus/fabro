-- `filed_at_ms` on the work-item read view (denkhaus/work#1853, 2026-11-30):
-- when the item was FILED, derived once and stored, so the list sorts by
-- it without a body parse per row.
--
-- The rule mirrors the materializing adapter's write path
-- (`fabro_work::materialization::filed_at`): an `Original-Created`
-- trailer on its own line in the body wins — an item migrated from the
-- retired seeds tracker was imported with the import's timestamps, its
-- true creation time lives in that trailer (ADR-0032 section 9) — and
-- otherwise the tracker's creation date is used. No usable date stays
-- NULL and sorts last.
--
-- The backfill is ONE-TIME: the migration ledger applies this file once.
-- Re-deriving an existing row yields the same value (the write path
-- recomputes it on every `put`), so a replay of the three UPDATE
-- statements is a no-op by outcome. The trailer's time is read at second
-- precision here, and a row re-materialized later carries the exact
-- milliseconds. (No semicolon inside this file's comments: the
-- statement splitter reads them.)
--
-- Permanent schema (no removal deadline): a column of the read-view store
-- ADR-0050 decides on, not a compatibility shim.

ALTER TABLE work_item_views ADD COLUMN filed_at_ms INTEGER;

-- Migrated items: the `Original-Created: <RFC 3339>` trailer at the
-- start of a line (the body's first line included). An unparsable time
-- leaves the row for the next statement.
UPDATE work_item_views
SET filed_at_ms = CAST(strftime('%s', substr(work_item_views.body, trailer.at, 19)) AS INTEGER) * 1000
FROM (
    SELECT project_id, item_key,
           instr(char(10) || body, char(10) || 'Original-Created: ') + 18 AS at
    FROM work_item_views
    WHERE filed_at_ms IS NULL
) AS trailer
WHERE trailer.project_id = work_item_views.project_id
  AND trailer.item_key = work_item_views.item_key
  AND trailer.at > 18
  AND substr(work_item_views.body, trailer.at, 19) GLOB '[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]T[0-9][0-9]:[0-9][0-9]:[0-9][0-9]';

-- Native items: the tracker's creation date.
UPDATE work_item_views
SET filed_at_ms = created_at_ms
WHERE filed_at_ms IS NULL AND created_at_ms IS NOT NULL;
