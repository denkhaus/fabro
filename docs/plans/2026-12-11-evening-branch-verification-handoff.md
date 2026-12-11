# Handoff: evening verification and deploy of the day-line review branches (2026-12-11)

Transport artifact per ADR-0036 — delete this file (`git rm`) in the
consuming session once its demands are landed or re-filed.

## Situation

This morning's code review of the overnight line (diff
`b609f6e90...HEAD`, PRs #924–#941, 15 commits) produced 11 findings,
filed as work items. The resource-constrained day machine prepared the
fixes **without compiling or running any test** (user directive
2026-12-11): every fix sits on its own feature branch, committed and
pushed. This machine verifies, merges, and deploys.

## The branches, in merge order

1. `fix/work-2143-checkpoint-failure-skip` — Closes denkhaus/work#2143.
   `failure_after_commit()` now excludes the checkpoint-failure class
   (pin test included). Rust: `lib/components/fabro-petri/src/hooks.rs`.
2. `fix/work-2145-claim-side-escalation-marker` — Closes denkhaus/work#2145.
   Escalation idempotency moved onto the claim row; RunNotice re-scan
   removed. **Carries migration
   `lib/foundation/fabro-db/migrations/2026121101_work_claim_merge_stall_escalation.sql`**
   (adds `work_claims.merge_stall_escalated_at_ms`, permanent, no
   backfill). Rust: claims store, links store, work_reconciler, plus
   three `WorkClaim` literal sites (hold.rs, acceptance.rs,
   adjudication_queue.rs).
3. `fix/work-2144-closing-pass-admission-filter` — Closes denkhaus/work#2144.
   nu only: closing-pass admission pre-check over the project's LIVE
   claims (one batched read per project); `project-claims-argv` added to
   `work_channel.nu`; smoke fixture gains claims rows and pins the
   filtered entries.
4. `docs/work-2147-soft-stop-pr-carveout` — Closes denkhaus/work#2147.
   Comments only (work_reconciler.rs): names the PR carve-out and the
   reconciler-next-pass release mechanism.
5. `fix/work-2148-standards-debt-cheapest` — Refs denkhaus/work#2148 (PARTIAL).
   Two of five findings: typed `deletionBlockers` fixtures in
   `runs.preferences.test.tsx` and `classify_linked_item` extraction in
   `handler/deletion.rs`.
6. `docs/substrate-provider-adr` (not part of tonight's deploy) —
   ADR-0061 + GLOSSARY entries from the substrate design session; PR it
   whenever convenient.

## Verification (cheapest first, per branch)

- 2143: `cargo nextest run -p fabro-petri`
- 2145: `cargo nextest run -p fabro-work -p fabro-server` (the extended
  pin test is `an_overdue_awaiting_merge_claim_escalates_once`; it now
  also asserts the claim-side marker). Migration runs at server start.
- 2144: `nu .fabro/workflows/adjudicator/scripts/closing-pass-smoke.nu`
  — the updated expectations are show=5, claims=1, radius=4, close=3,
  already_closed=["denkhaus/work#3"], verdict_pending=["denkhaus/work#8"].
  Also rerun the other adjudicator/triager smokes that import
  `work_channel.nu`.
- 2148: `cd apps/fabro-web && bun run typecheck && bun run test`;
  `cargo nextest run -p fabro-server` for the deletion.rs helper.
- Standard gates before merge: `cargo +nightly-2026-04-14 fmt --all`,
  `cargo +nightly-2026-04-14 clippy --workspace --all-targets -- -D warnings`
  — all Rust changes were written uncompiled; expect possible small
  fmt/clippy nits, fix on this machine.

## Known deliberate trade-offs

- 2145 keeps the safe race direction: a failed marker write re-files one
  notice on the next pass (never the silent-loss direction).
- 2144's door-refusal backstay (the #2122 `[close_not_closable]` arm)
  stays in place — the filter cannot check the verified writer's
  provenance, only the door can.

## Not tonight (follow-ups on denkhaus/work#2148, deliberately deferred)

The enum twin bridge in `lib/components/fabro-tool/src/run_queue.rs`
(needs a JsonSchema-bearing foundation enum), the `work_reconciler.rs`
split decision, and the `DeletionBlockerItem.item_state` primitive.

## Item states on the tracker (project fabro, server mirtuell.net)

- #2143, #2144, #2145: open, commits say `Closes` — the chain closes on merge.
- #2146: closed this morning (the reader-reuse demand was a spec phantom:
  no triager/merger consumer exists — close reason carries the evidence).
- #2147: open, closes with the docs branch.
- #2148: open, partial; the three deferred findings ride it.

## Suggested skills

- `forgejo-cli` / `forgejo-workflow` — opening and driving the PRs for the
  branches above.
- `code-review` — a quick two-axis pass over each branch before merging
  (small diffs, fixed point `origin/denkhaus`).
- `iterate` — if tonight is a full cycle; the sprint ledger rules apply
  (`just gates`, sprint close via `scripts/sprint-close.nu`).
- `grilling` — only if the deferred 2148 findings get designed tonight.
