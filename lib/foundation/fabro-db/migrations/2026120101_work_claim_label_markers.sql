-- Claim-label projection markers (denkhaus/work#1857, 2026-11-30): the
-- ledger's record of WHEN the forge last proved a claim's label state.
--
-- The outbox is the one owner of the projection. Before these columns
-- the reconciler could not tell a projected claim from an unprojected
-- one, so its 30-second sweep re-projected EVERY live claim and re-cleared
-- EVERY awaiting-merge claim — forge requests proportional to time and
-- to the number of live claims, not to claim transitions. That sweep was
-- the standing consumer behind the hourly tracker-quota exhaustion
-- (denkhaus/work#1838).
--
-- Writers (each writes the marker ONLY after the forge answered, in the
-- same transaction as the outbox completion when the outbox applied):
--   label_projected_at_ms — the run-id label is on the item (the claim is
--     granted or active);
--   label_cleared_at_ms — the label is off the item and its object is
--     deleted (the claim is awaiting_merge, landed or released).
-- The two markers are exclusive: writing one clears the other.
--
-- Readers: the reconciler asks the row first and calls the forge only
-- when the marker is missing or stale; label GC runs per project when a
-- clear was recorded since the last collection.
--
-- No backfill: NULL means "not known to be projected", which is exactly
-- the pre-marker state — the first pass after the deploy projects each
-- live claim once and marks it. Permanent schema (no removal deadline).

ALTER TABLE work_claims ADD COLUMN label_projected_at_ms INTEGER;
ALTER TABLE work_claims ADD COLUMN label_cleared_at_ms   INTEGER;
