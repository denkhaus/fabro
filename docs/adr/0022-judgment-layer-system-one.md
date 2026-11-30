# ADR-0022: Judgment layer (System One) — shadow-first semantic gates

- Status: Accepted
- Date: 2026-09-20
- Deciders: user (grilling rounds 1-2 in chat), agent (analysis + live probes)
- Seeds: fabro-8e13 (shadow hook), fabro-d4c6 (evaluation replay), fabro-deee (reviewer pre-table), fabro-b506 (fabro-llm provider)
- Supersedes: none (extends the report-only preflight doctrine of fabro-83df; dogfooding per ADR-0012)

## Context

The loops' LLM stages make semantic decisions at reasoning-model prices
(measured planner laps: $0.019-0.143 / 28-94 s), while deterministic
preflight scripts cover only greppable facts (tracker_guard, planner
preflight). Between the two sits a class of judgments that is semantic
but not generative: is this changed file residue, is this failure flaky,
is this seed's basis moot. TypeSafe's System One model Jev answers
exactly those as typed judgments (choice/score/noul) with calibrated
probabilities and confidence, input-only billed at ~$0.042/Mtok; live
probe 2026-09-26: 3-question triage in 0.59 s for $0.00003. Gateway
reality: the direct TypeSafe API is waitlist-only; OpenRouter's
/api/alpha/decisions is the only public access today.

## Decision

1. Shadow-pilot first: judgments are journaled, no engine decision
   consumes them (fabro-judgment-v1 stream, own file per run).
2. Vehicle: non-blocking host-side stage_complete hook
   (`judgment-shadow`), sandbox=false — the OpenRouter key stays in
   server env and never enters a run sandbox or a prompt.
3. First use case: reviewer residue adjudication + verdict pre-screen
   in ONE fan-out call over the evidence state.
4. Advisory by default. Autonomy only for low-consequence decisions
   (retry triage) at confidence >= 0.85; irreversible calls (seed
   close, review verdict, tool block, model choice) stay advisory or
   human-gated.
5. Fail-open + degraded-mode journal on every error path, mirroring
   the preflight doctrine.
6. Gateway: OpenRouter now; provider keeps base_url configurable for
   the direct TypeSafe API once waitlist opens.
7. Internal-first (own loops); a product-level judgment stage type is
   a later decision gated on pilot evidence.
8. Canonical domain term: "Judgment" (hook, provider, model-catalog
   kind). Vendor and model names appear only in catalog entries.
9. Evaluation before any threshold goes live: replay run journals and
   review records, derive agreement + confidence report, then set
   thresholds as graph attributes with code defaults.
10. Tests run against a scripted twin (twin_openai pattern); the
    quality gate never needs live OpenRouter or credentials in a
    sandbox. Live validation is the shadow phase itself.
11. Session-side vehicle: ONE shared repo script
    `.fabro/scripts/judgment.nu` (Nushell, fail-open by contract,
    fabro-judgment-v1 log lines, key from env only, version-pinned
    model) serves the local session skills (iterate / integrate /
    merge-upstream — the 2026-09-16 skill boundary keeps it out of
    workflow prompts); the engine hook (fabro-8e13) may reuse it
    instead of adding its own HTTP path. Session judgments log to a
    canonical default path OUTSIDE the repo
    (~/.local/state/fabro-judgments/<YYYY-MM-DD>.jsonl — named
    identically in all three session skills; --log-file is an override
    for the engine stream .fabro/judgments/<run_id>.jsonl), so the
    session logs never scatter and the same evaluation tooling reads
    both streams.

## Amendment 2026-11-30 — one judgment client (denkhaus/work#1858)

Point 11 named `.fabro/scripts/judgment.nu` as the session vehicle with a
version-pinned model. The client had since existed three times with two
endpoints and two model spellings (architecture review, sprint 105). It
is now ONE:

- `fabro judgment` is the vehicle: a CLI verb over
  `fabro_llm::judgment` — the request on stdin or a file, `--log-file`,
  the provenance flags, the fail-open degraded record on every path.
- The log schema lives once, in Rust (`fabro_llm::judgment::log_line`),
  in the shape the two streams already hold; the golden lines of the old
  session tool pin the verb against it.
- `judgment.nu` is a thin wrapper with today's argument shape; the
  develop hook (`judgment-shadow.nu`) forwards to the verb too and keeps
  its own HTTP path only until the pinned CLI knows the verb.
- Both align to the engine's constants (`/api/v1/systemone`, the
  `jev-latest` alias); the verb's `--model` flag is the escape hatch for
  a pinned id. This supersedes the "version-pinned model" clause of
  point 11 for the session instrument (operator decision 2026-11-30).

## Consequences

A cheap semantic tier opens between deterministic preflights and
reasoning laps without weakening any existing guard (conditions still
outrank every model call). New external dependency (OpenRouter alpha
endpoint) is mitigated by fail-open and version-pinned model ids.
Calibration in fabro's domain is unproven until the fabro-d4c6
evaluation report exists; fabro-deee (reviewer integration) is blocked
on that report by dependency.
