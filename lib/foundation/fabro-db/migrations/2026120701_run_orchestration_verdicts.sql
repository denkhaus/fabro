-- Materialized latest-verdict read model (denkhaus/work#1621, 2026-12-07):
-- the latest `run.orchestration` verdict per (run_id, field), written by
-- the record append door in the same transaction (the ADR-0050/#1385
-- house pattern), so `latest_verdicts_by_run` answers from an indexed
-- SELECT instead of folding and JSON-decoding every verdict record ever
-- written. The pair (run_id, field) is the verdict's identity — one
-- writer per field (ADR-0039), the append's per-run monotonic seq makes
-- each door write the latest by construction. A side table, not a column
-- on platform_records, because that table is kind-generic and this read
-- model belongs to exactly one kind. A run with no row stays `pending`
-- (pending is the absence of a verdict, never a row that says so).
--
-- Permanent schema (no removal deadline): the table is the read model's
-- home, not a compatibility shim — the append door keeps it current for
-- the gears' lifetime.
--
-- Backfill: existing verdict records derive once here — the journal fold
-- runs exactly one time, in this migration. The `field`/`verdict` values
-- are read with json_extract off the stored record JSON; the GROUP BY
-- keys the same pair the door writes, and SQLite's max() aggregation
-- takes the bare `verdict` column from the row carrying MAX(seq) — the
-- latest record per pair. A record whose JSON carries no field or
-- verdict (not a well-formed run.orchestration payload) filters out
-- rather than failing the upgrade.

CREATE TABLE run_orchestration_verdicts (
    run_id        TEXT NOT NULL,
    field         TEXT NOT NULL,
    verdict       TEXT NOT NULL,
    seq           INTEGER NOT NULL,
    written_at_ms INTEGER NOT NULL,
    PRIMARY KEY (run_id, field),
    CHECK (seq >= 1),
    CHECK (field IN ('merge', 'closable')),
    CHECK (verdict IN ('parked', 'enabled', 'refused', 'verified'))
);

-- The field-first index: `latest_verdicts_by_run` reads one field's rows
-- ascending by run id (a gear's queue is deterministic), the primary key
-- serves the single-run lookup.
CREATE INDEX run_orchestration_verdicts_field_run_id
    ON run_orchestration_verdicts (field, run_id);

INSERT INTO run_orchestration_verdicts (run_id, field, verdict, seq, written_at_ms)
SELECT
    run_id,
    json_extract(record_json, '$.field'),
    json_extract(record_json, '$.verdict'),
    MAX(seq),
    MAX(recorded_at)
FROM platform_records
WHERE kind = 'run.orchestration'
    AND json_extract(record_json, '$.field') IS NOT NULL
    AND json_extract(record_json, '$.verdict') IS NOT NULL
GROUP BY run_id, json_extract(record_json, '$.field');
