# Handoff: morning session 2026-12-12 — blocked-queue recovery state (ADR-0036)

Delete this file (`git rm` + branch door PR) once its demands are consumed.

## Line state at shutdown (2026-12-12 ~01:10 CET)

- All five gears OFF (operator stopped them). Deployed tip: `4da990ae823e` (image `0.362.0-fork.53-4da990ae823e`, tofu pin pushed, commit `6dda656` in fabro-tofu).
- Blocked count: 80. Of the 78 baseline parks: 3 legitimately folded to succeeded (items #2123/#2023/#2130 closed — the #2155 chain worked for closed-item parks), 5 are the claim runs in the correction race (see below), the rest hold.
- Locked items: #2033, #2054 (operator locks — do not unlock without the operator).
- 21 live claims held, including the five below.

## First checks tomorrow

1. **The five refused-verdict claim runs** (work#2099, #2093, #1428, #2022, #2112; runs 01M9H9TTYJFVR0RF9ZDRN944Z6, 01M9H7HATYBH4H9P3PFBFCDWS5, 01M9H3H5BFFE2XWWDZAPXXWNAQ, 01M9H2CHYJ0BNHBE5ENN482P7G, 01M9GR2YBD7NXQ98TD9WY70J13): the failed adjudicator lap 01M9KJS50FDH0SEWRFVBMKXT1W wrote WRONG refused verdicts on them (flip-flop; the last write wins). If the reconciler released their claims overnight, the first develop lap re-claims them and re-parks with the planner notes (one wasted lap each, no data loss). If gears start, watch the first adjudicator lap re-park them correctly (overwrite refused with parked + note rationale).
2. **Blocked count vs 80** after starting gears: it must FALL as the #2155 chain settles parks. If it stands still after two adjudicator laps, escalate — do not merge or deploy more point fixes.
3. **Un-arm the old wave**: the wrong refused verdicts were written by the lap BEFORE the #2165 fix exists. The fix is not built yet.

## Unfinished subagent work (uncommitted, on disk, subagents dead)

- `~/dev/fabro.fix-work-settle-already-landed-packet` (work#2165, 10 files): settle rule + deterministic skip + graph-loop termination + the within-lap budget-burn skip. NOT committed. Assess, finish or restart via a fresh subagent (brief is in the session log; requirements: facade-only tracker access, `Refs denkhaus/work#2165`, no Closes, no merge).
- `~/dev/fabro.fix-work-2154-part-e-planner-relane` (work#2154 Part E, 26 files): operator lifted the work#1065 rule — a run may re-lane an UNAMBIGUOUS misroute; lock wins; audit trace required. NOT committed. Same assessment.

## Open items to drive (priority order)

- #2163 (p1): the ~30 refused claim-less parks have no surface — they stay blocked forever until a sweep arm exists.
- #2164 (p2, operator's find): deletion door must weigh the `fabro:run` label + patch-visibility fact (invariant: runs of open items are never deletable regardless of links).
- #2154 Part E decision executed: rule work#1065 is LIFTED (operator, 2026-12-12) — finish the capability.
- #2162, #2160, #2159, #2158 (operator question must park the run under human_needed indefinitely), #2150, #2151, #2149, #2148 — queue.

## Rules in force (do not relearn the hard way)

- Tracker access ONLY via the facade (`fabro work --server https://mirtuell.net`), never `gh` on issues; `gh` only for PRs.
- PRs carry `Refs work#N`, never `Closes` — the manager closes through the facade.
- Irreversible actions (delete, reset, fork pushes) go through the question tool with the audit list first. Deletion checklist: blockers, claims, untriaged observations, AND the `fabro:run` label criterion.
- Metric first: blocked count vs baseline (80) after every deploy; two stationary adjudicator laps = escalate.

## Overnight additions (2026-12-12, after shutdown decision)

- **PR #958** (open, pushed): work#2165 complete — settle rule taught (prompt + pins), deterministic within-lap skip (settle reads fresh verdicts), graph loop ends on consumed packet list (25 packets <= 26 firings), no second verdict write on settled runs. Two-lap smoke pins the chain. Merge tomorrow, then deploy, then measure blocked vs 80.
- **PR #959** (open, pushed): work#2154 Part E complete — the work#1065 rule (lane move user-only) is rewritten with the operator exception (2026-12-12): runs may re-lane an UNAMBIGUOUS misroute to unlaned+ops, lock wins, audit comment on the item, evidence mandatory. Door enforces lock/target/audit; the ambiguity judgment stays prompt-side (honest split, pinned).
- Merge order tomorrow: #956 (this handoff, consume+delete) first, then #958 and #959 after evidence review, then one window.
