---
name: integrate-and-deploy
description: One operator round that moves the line's landed work into the running server — pull upstream commits, two-axis code review plus architecture review, triage the findings (fix or file), pass the bench gate, then drive the deploy window. Invoke it by name for that round.
disable-model-invocation: true
---

# Skill: Integrate and Deploy

The window's point: merged work and the deployed binary move **together**.
A definition that lands without its engine vocabulary burns a failed
automation fire on every schedule tick (2026-12-14: the develop gear down
for hours on a 422 unknown `x.*` attribute). This round closes that gap
end to end; each step gates the next.

## 1. Pull the landed work

Tree clean, then `git pull --ff-only origin denkhaus` (trunk). Record the
review range once: fixed point = pre-pull HEAD, tip = new HEAD. Every
later step reviews exactly this range.

Done when: the tree sits at origin/denkhaus and the range
(`git log <fixed>..HEAD --oneline`) is written down. Sweep the window's
server health too (`rootprint hist` over the range's span, WARN/ERROR
only): pass-time server failures never show in the PRs, and they join
step 3's triage as findings.

## 2. Review the range — three subagents, one message

Spawn in parallel, each with a fresh context:

- **Standards** and **Spec** per the `code-review` skill (fixed point =
  the recorded base; the Spec agent fetches each commit's work item via
  `fabro work --server <host> show --project fabro <n> --json`).
- **Architecture** per the `improve-codebase-architecture` skill, scoped
  to the range's files (recent-change weighting).

Done when: all three reports are in hand, the two review axes are
aggregated under `## Standards` / `## Spec` (the code-review skill's
format), and the architecture candidates are listed by strength. Add
three checks the review skills do not carry, per the line's review
discipline:

- **Live premises**: cited runs, PRs, forge or server settings are
  verified against the live source, never against the tree or the
  citation itself (a stale premise once shipped a config revert the
  line implemented in good faith).
- **Mixed-cycle residue**: a PR from a run with more than one claim or
  a failed stage gets out-of-spec-content scrutiny — abandoned-cycle
  worktree residue rides later cycles into the diff.
- **Docs completeness**: every new HTTP surface in the OpenAPI spec,
  new crates/commands in AGENTS.md, crystallized decisions as ADRs,
  strategy docs where the touched area has one, ADR-0033 language gate
  over every artifact.

## 3. Triage the findings — fix or file, nothing unclassified

Route every finding by one question: does it block this window?

- **Fix in the round**: delegate to a subagent on an isolated worktree
  (`wt switch --create <branch> --no-cd` in the owning repo). The fix
  merges back and pushes before step 5 — `just deploy build` refuses a
  local tip ahead of origin/denkhaus.
- **File**: `fabro work create` with the body via `--body-file -`;
  dedupe first — a finding an open item already carries links to that
  item instead of earning a second filing. A lane is a routing decision
  made per item: loop assets, bench fixtures and infrastructure topology
  stay unlaned; never default `lane: develop`.

Done when: every finding is fixed-and-landed or filed-or-linked, and the
range carries no uncommitted state.

## 4. Bench gate

Two commands, in order — the gate is green only on both:

- `just up` (clean → image from the tree → compose up → smoke). Exit 42
  means another `just up` holds the lock: wait for the holder, never run
  a second pipeline (the 2026-08-25 SPA-mirror incident).
- `just bench-full` in `~/dev/fabro-test` — the deliberate full bench.
  The bench resolves `FABRO_SERVER` from the shell; a session carrying
  the prod export trips the bench's local-only guard (exit 2, the
  fabro-6041 hygiene rule). The fix is pinning the bench to the local
  stack — `FABRO_SERVER=http://127.0.0.1:32276` — never forcing remote.

Done when: both exit 0. A red gate stops the round here; the fix rejoins
at step 3.

## 5. The deploy window

Phase mechanics live in one place: the header of
`scripts/deploy-window.nu`. Read it before driving phases — it names
each phase's gates (pause → build → pins → plan → apply → arm → commit)
and the human moments it keeps outside.

Preconditions, both checkable:

- The tofu checkout (`~/dev/fabro-tofu`) is fresh AND carries every tofu
  feature applied from a worktree — merge those to main and push before
  any plan, or the plan reads the applied resources as drift and
  destroys them (2026-12-14: the volume-GC cron). State follows config;
  reconcile the config first.
- gopass is warm — `plan`/`apply` probe the store themselves; a cold
  store hanging IS the probe.

Drive `just deploy pause`, `build`, `pins`, `plan` — then STOP. Present
the plan to the operator; the plan review is a human moment (ADR-0041).
An explicit go moves on: `apply` (the skew check: server sha == the
pushed tip), `arm` (re-enables exactly the paused gears), `commit`
(commits the tofu pin; the push policy stays this session's).

Done when: the skew check passed, the gears read enabled, and the pin
commit exists on tofu main.
