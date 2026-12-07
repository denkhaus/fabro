-- denkhaus/work#1931: engine-side automation health. The DECLARED
-- health policy (a JSON object: stall_intervals, grace_minutes,
-- lap_latency_minutes — all optional, engine defaults apply) is input
-- on create/replace and part of the automation revision. The
-- enablement timestamp is scheduler-owned runtime state outside the
-- revision: stamped by the store when a trigger is created enabled or
-- flips disabled -> enabled, carried across a replace that keeps the
-- trigger enabled, and read by the health door's grace arm
-- (work#1928: the re-arm itself must never read as a stall).
ALTER TABLE automation_triggers ADD COLUMN health_policy TEXT
    CHECK (health_policy IS NULL OR json_valid(health_policy));
ALTER TABLE automation_triggers ADD COLUMN enabled_at_ms INTEGER;
