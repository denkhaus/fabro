-- The `none` observation state (work#2000, 2026-12-06): the birth state
-- of category=note records. A note cannot be triaged — the triager
-- sweep reads painpoints only — so it owes no triage decision and
-- carries no handling state; birthing it `untriaged` made every
-- note-writing run permanently undeletable (the run-deletion blocker
-- counts untriaged records).
--
-- The same rebuild renames the column `triage_state` to `state`: the
-- field is the state of the ENTIRE observation (untriaged is only one
-- of its values), not of its triage alone.
--
-- Permanent schema change (no removal deadline): the read model's
-- CHECK constraint enumerates the derivation's whole vocabulary, and
-- `none` joins it. SQLite cannot alter a CHECK in place, so this
-- migration rebuilds the table — same columns, same key, the widened
-- vocabulary, the renamed column — and carries every materialized row
-- across unchanged (no re-derivation: the write doors own the
-- derivation, and the vocabulary widening changes no existing value).

CREATE TABLE observation_triage_state_none (
    run_id        TEXT NOT NULL,
    seq           INTEGER NOT NULL,
    state         TEXT NOT NULL,
    derived_at_ms INTEGER NOT NULL,
    PRIMARY KEY (run_id, seq),
    CHECK (seq >= 1),
    CHECK (state IN ('untriaged', 'filed', 'in_progress', 'closed', 'reviewed',
                     'filing_blocked', 'none'))
);

INSERT INTO observation_triage_state_none (run_id, seq, state, derived_at_ms)
    SELECT run_id, seq, triage_state, derived_at_ms FROM observation_triage_state;

DROP TABLE observation_triage_state;

ALTER TABLE observation_triage_state_none RENAME TO observation_triage_state;
