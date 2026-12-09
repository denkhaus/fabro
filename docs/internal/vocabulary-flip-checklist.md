# Vocabulary-flip checklist (work#1997)

Every wire vocabulary enum a consumer can match on — the run status
vocabulary (`RunStatus` / `RunStatusKind`), the lifecycle transition
vocabulary (`RunLifecycleKind`), control actions, event kinds — is a
flipped surface: renaming, adding, or retiring a variant changes what
every consumer of that surface reads. This checklist is the rule that
a flip lands with ALL of its consumers in the same change.

Born from the work#1908 bounce: the flip's own diff re-contracted one
test family, and the gate caught the remaining consumers three stages
later as 8 deterministic FAILs none of which the flip's diff caused —
a full tester stage plus a revert+rerun diagnosis for stragglers.

## The checklist — every step in the SAME change

1. **Inventory the variants.** List every variant of the flipped enum
   (strum `VariantArray` makes this exhaustive) and decide, per
   variant, whether it is renamed, retired, or untouched. The retired
   and renamed variants' OLD strings are the sweep terms.

2. **Run the sweep** — mandatory before the flip lands:

   ```sh
   just vocab-sweep <old-variant-string> [more...]
   ```

   The recipe (`scripts/vocab-sweep.nu`) sweeps every consumer surface
   — `lib/`, `apps/`, `test/`, `docs/` (including the OpenAPI spec),
   `scripts/`, and the `.fabro` workflow/script/skill assets (the `.nu
   fixtures and prompts) — for the old strings, and exits RED naming
   every remaining consumer. A flip is not landed while the sweep is
   red; update every consumer the sweep names in the same change.
   Run-history archives (journal, reports, reviews) are excluded on
   purpose: a past mention is an archive, not a consumer.

3. **Prefer typed consumers where feasible** (the work#1519 spirit):
   a literal status/transition string in an assertion or fixture is a
   silent straggler-in-waiting. Replace it with the typed enum from
   `fabro-types`:

   - `json!({"kind": RunStatusKind::HumanNeeded})` — the enum
     serializes to its wire form, and a rename recompiles this site.
   - `status.parse::<RunStatusKind>()` then `assert_eq!` on the enum —
     a renamed wire form fails the parse at the assertion, not three
     stages later at the gate.
   - Fixture helpers take the enum (`fn run_status_response(run_id:
     &str, status: RunStatusKind)`), never a bare `&str`.

   Feasibility boundary: raw mock-wire fixtures quoted as whole JSON
   strings (snapshot-shaped bodies) stay literal — the sweep step, not
   the type system, is their net.

4. **Sweep the snapshots.** Insta snapshots quote the wire strings too:
   after a flip, `cargo insta pending-snapshots` must be EMPTY before
   the change lands — review each pending, then accept.

5. **Re-run the sweep after every follow-up edit** until it stays
   green. A consumer you miss in a late fix is exactly the bounce this
   checklist exists to prevent.

## Record

A flip that lands under this checklist records the sweep (the recipe
output in the run transcript, or the green sweep in the PR body) — the
recorded sweep is the closure evidence work#1997 asks for.
