-- denkhaus/work#1716: the newest slot a schedule trigger skipped, and why
-- (a JSON object: at, reason). NULL = nothing skipped (or the scheduler
-- cleared the record at a firing slot). Scheduler-maintained runtime
-- state outside the revision; create/replace resets it by never writing
-- it (normalize_replace strips client-supplied records, like the
-- provider-window facts).
ALTER TABLE automation_triggers ADD COLUMN skip_state TEXT
    CHECK (skip_state IS NULL OR json_valid(skip_state));
