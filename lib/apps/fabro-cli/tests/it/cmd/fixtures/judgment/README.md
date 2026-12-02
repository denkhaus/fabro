# Judgment golden fixtures

Captured on 2026-11-30 from `.fabro/scripts/judgment.nu` as it was
before it became a wrapper around `fabro judgment` (denkhaus/work#1858):
the session tool's stdout record (`*.record`) and `fabro-judgment-v1` log
line (`*.line`) for `request.json` against a scripted stub of the
endpoint, at the script's then-default model.

`tests/it/cmd/judgment.rs` replays the same inputs through the verb and
compares every field except `ts`, `latency_ms` (wall clock) and, on the
endpoint-error line, `questions_hash` (the nu script logged an empty
hash there because its failure closure captured the field before the
request parsed; the verb records the real digest).

The stub answers:

- `nu-session-ok`: 200 with a choice, a noul and a score answer
  (the score answer carries a `legend`) and `usage.cost`;
- `nu-session-endpoint-error`: 500 with `{"error":{"message":"boom from
  upstream"}}`;
- `nu-session-no-key`: no `OPENROUTER_API_KEY` in the environment.

The corpus under `~/.local/state/fabro-judgments/` is the evaluation
corpus (ADR-0022), so these lines are the shape the verb must keep.
