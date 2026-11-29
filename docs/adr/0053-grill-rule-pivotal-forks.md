# ADR-0053: The grill rule recalibrates to pivotal forks

Date: 2026-11-29. Status: accepted (operator decision, retro sprint 94,
2026-11-21; simplification pass denkhaus/work#1540).

## Context

The operator's retro-sprint-94 finding: "we are failing at our own rules
on all levels — the self-healing forces are being killed by them." The
grill-everything default was the named example: an envelope KEY NAME was
grilled. The iterate skill's standing rules carried the mandate at full
width — "EVERY design/mechanism/standing-rule choice is grilled BEFORE
implementation … not only pivotal ones" and "Public-contract NAMES
(graph attributes, API fields, tool names, CLI flags, settings keys) are
pivotal too: surface naming for user decision before the first commit"
(`.agents/skills/iterate/SKILL.md` Phase 1, `reference/select.md`
grilling format) — so naming details and internal keys consumed full
grill rounds and blocked repair work on ceremony that guarded nothing.

## Decision

Grill scope narrows to pivotal forks; everything else decides inline and
records.

- PIVOTAL forks — the ones that grill, with the full grill-with-docs
  format (pitch, pre-screen, question rounds, ADR/glossary entry):
  public contracts (the shape and semantics of user-visible surfaces —
  API fields, graph attributes, tool names, CLI flags as CONTRACT, not
  as names), standing-rule changes, and irreversible shapes.
- Naming details and internal keys (including settings keys that are
  internal envelope plumbing) decide inline and record: the chosen
  name, its rejected alternatives, and the reason land in the item body
  or the ADR without a user grill round.
- The record duty is untouched: a non-pivotal fork that ships UNRECORDED
  is still a finding. Only the ceremony shrinks, never the record.

The mechanical edit (loop-lane work, see Consequences) touches three
sites in `.agents/skills/iterate/`:

1. `SKILL.md` Phase 1, the grill bullet: "EVERY
   design/mechanism/standing-rule choice is grilled BEFORE
   implementation" becomes "PIVOTAL forks (public contracts,
   standing-rule changes, irreversible shapes) are grilled BEFORE
   implementation — run the ACTUAL grill-with-docs procedure, never an
   ad-hoc presentation. Naming details and internal keys decide inline
   and record (chosen name, alternatives, reason in the item or ADR)."
   The round-format sentence (question tool, options, pre-screen, noul)
   and "The full format: `reference/select.md`" pointer stay.
2. `reference/select.md`, the "EVERY decision point is grilled BEFORE
   implementation" bullet: drop "for EVERY
   design/mechanism/standing-rule choice — not only pivotal ones";
   state the pivotal-fork definition from this ADR and the
   inline-and-record rule for the rest.
3. `reference/select.md`, the "Weichenstellende decisions belong to the
   user" bullet: keep the user-ownership of pivotal forks, drop the
   blanket "Public-contract NAMES … are pivotal too" extension — a
   public-contract SHAPE is pivotal; its naming details are not.

## Consequences

- The `.agents/` edit itself is loop-lane work (ADR-0049 keeps
  `.agents/**` develop-hidden; ADR-0051's deferral channel): this ADR
  is the decision record and carries the exact replacement wording, so
  the local session edit is mechanical, not a re-design.
- Duplicated rule merges: after the edit, the grill mandate lives ONCE
  in `reference/select.md`'s format section; `SKILL.md` keeps only the
  Phase-1 one-paragraph statement and the pointer.
- The simplification walk (this pass) checked the develop-writable rule
  inventory for the other retirement classes and found: no orphaned
  `.fabro/scripts/**` tooling (every script is battery-runner or
  skill-referenced), no `.seeds`/`@fabro` remnants beyond their
  retirement notes, and the gate bundle already consolidated
  (work#1445's verification commons). The one dead-rule instance found
  — the stale `.agents`-is-a-mirror claim in the develop workflow's
  PROJECT_FACTS — is dissolved in the same pass (only
  `.agents/skills/rust-style-guide/` is a `just sync-style-guide`
  mirror; the other skills are hand-edited local sources hidden from
  the develop line by ADR-0049's fs_hide decision).
- This ADR is the template the item demands: the next incident's first
  response is removal (one decision record, prose deletion), not
  another rule layer.
