# The run checkout pipeline

Who prepares what, from create to sandbox — the one-page map (grown from
the 2026-11-14 retry-on-lab archaeology: three crates, 30+ minutes of
grep).

```
create/retry/fork          engine (petri)              sandbox
     │                          │                         │
     ├─ platform worktree ──────┤                         │
     │  lib/apps/fabro-server/  │                         │
     │  server/petri_runs.rs    │                         │
     │  prepare_run_worktree()  │                         │
     │  → GitCheckout::prepare_worktree()                 │
     │    (git_checkout.rs: bare-clone cache +            │
     │     fetch selector + worktree add)                 │
     │  → /storage/scratch/<run>/worktree                 │
     │    at the target branch tip                        │
     │                          │                         │
     │  The run branch: fabro/run/<run-id> — created by   │
     │  the RUN's own checkpoint commits (pushed), or by  │
     │  a fork's seeding (fork.rs writes the RunBranch     │
     │  record; the engine's restore creates it).         │
     │                          │                         │
     ├──────────────────────────┤                         │
     │  checkout step (at start): pack_clone() packs the  │
     │  PLATFORM worktree into the sandbox                │
     │  vendor/petri/crates/attractor/steps/src/          │
     │  checkout.rs::seed()                                │
     │                          ├──→ sandbox /workspace   │
```

Key facts:

- The PLATFORM (fabro-server) prepares the worktree; the ENGINE packs
  it. Nothing clones inside the sandbox.
- Git ownership (work#1998 → work#2032): the platform prepares the
  worktree as the server-side user (ubuntu), the sandbox runs as root,
  and libgit2 (git2, behind `fabro validate`'s worktree discovery)
  refuses `repository path is not owned by current user` when
  `/workspace/.git` arrives carrying the packing-side uid. The durable
  fix (work#2032) is at the pack source: the checkout step's archive
  (`checkout.rs`, through the fork module
  `fork_checkout_ownership.rs`) writes every entry with uid/gid 0 and
  no user/group name, so extraction by ANY user lands that user's own
  ownership — root extracts root-owned, a non-root user cannot chown
  at all. Mode bits and mtimes still survive. The earlier bridge
  (`.fabro/Dockerfile.toolchain` bakes
  `git config --system --add safe.directory /workspace`, system level
  so test subprocesses with isolated HOMEs still see it) stays as
  belt-and-braces for archives that predate the fix.
- A fresh run's worktree sits at the target branch tip; the run's
  checkpoint commits make it drift. A SUCCESSFUL run's branch is pushed
  as `fabro/run/<run-id>` (run_publish, the PR basis — the merger
  integrates these branches); a failed run's branch never reaches the
  origin (see "The run work lifecycle" below).
- A fork does NOT re-prepare: it seeds from the source's checkpoint
  (`fabro_petri::fork` — records, snapshots, run branch) and the
  successor's worktree is restored from that branch at start.
- retry-on-latest (work#1320) is the exception that re-prepares: the
  create path cuts the worktree at the CURRENT tip and
  `run_rebase.rs` cherry-picks the source run branch's commits on top.
- The toolchain environment is cooked at run init from the CHECKOUT
  (ADR-0042): the checkout's `.fabro/Dockerfile` (or the line's
  `Dockerfile.toolchain`) is the build context. A workflow DEFINES
  environments (`[environments.<id>]`); the create request SELECTS one
  (`--environment` / the automation body's `environment:` field) —
  declaring without selecting falls to the default sandbox (#1319).

Cook cost budget (user directive 2026-11-14 — plan with it): the cook
adds 0–30 minutes to the FIRST lap at a new checkout state — 0 when
every layer is a cache hit, ~10 minutes when only the compile layer
rebuilds (deps stay cached via the chef pattern), up to 30 minutes
cold (observed specimen: run 01M7D3E048F94C7X21Q9HYPAT4 on
2026-11-14). With the line merging PRs hourly, nearly every lap is the
first at its tip. The line graphs' stall timeouts carry this —
develop 63m (comfortable), merger 46m (tight with merge work),
adjudicator 31m (at the ceiling: a cold cook plus any stall kills the
lap) — until #1335's pinned release binary replaced the CLI compile and
collapsed the cook to layer hits + downloads.

## The sandbox fabro CLI: release-coupled by design (work#1978)

The toolchain image does NOT carry the checkout's CLI build. The cook
installs the pinned RELEASE binary from GitHub releases
(`.fabro/Dockerfile.toolchain`'s fabro upgrade door): it reads the
checkout's workspace version from Cargo.toml, fetches
`releases/latest`, and fails the build loudly when the trunk version
has no release yet ("cut the release for this tip"). The sandbox CLI is
therefore the latest RELEASED fabro — deliberately the same binary the
operator uses, version-checked against the checkout. A trunk tip whose
verbs are newer than the release rides the released surface until the
next cut; `FABRO_VERSION_TAG` pins an exact tag (rollback/emergency
escape hatch only). The server-version lockstep on deploys is the
release-pin digest arm (work#2092, no build arg and no engine-side
threading): the release-pin stage ADDs the GitHub API's
`releases/latest` document, trims it to the `tag_name` line, and the
fetch layer's `COPY --from` keys on the trimmed file — a deployed new
release busts exactly the fetch layer and the layers after it while
the dep cooks stay cached, so the sandbox CLI lands in lockstep with
the deployed server by construction.

Two consequences, both contract:

- **Loop assets must respect the released CLI surface** (the authoring
  rule lives in the iterate skill's `reference/build.md`): call only
  verbs the LATEST RELEASE carries, or feature-detect up front
  (`fabro <verb> --help` exit-code probe — work_channel's
  `verb-supported`) and take the loud fallback. The checkout-context
  posture (ADR-0042) covers the SOURCES a run tests, never the CLI
  surface a stage calls.
- **A stage's read must ride the right CLI grammar.** work#1978's
  production skip (run 01M946Z8D2, seq 19) was NOT CLI staleness: the
  evidence guard's observation read went through the work-wrapped
  `call` shape (`fabro work --server X observation ...`), which clap
  rejects as `unrecognized subcommand 'observation'` on EVERY CLI
  version — the release-coupled binary carried the verb all along
  (verb landed 2026-11-01, every release since fork.45 ships it). The
  registry contract stands: every door's argv lives in
  `.fabro/scripts/lib/work_channel.nu`, and evidence-smoke pins the
  no-op guard's facade transport, feature-detect, and envelope parse.

## The run work lifecycle (where work lives, who reaches it)

Grown from the 2026-11-14 retry-latest archaeology. Three stores, one
rule each:

- **Checkpoints → the SNAPSHOT repository.** Every stage's checkpoint
  commits on the run branch inside the workspace and publishes (as a
  bundle from the sandbox) into the server-side snapshot repository:
  `/storage/scratch/<date>-<runid>/petri/snapshots/<workspace>.git`
  (workspace e.g. `invocation-0-scope-0`). Refs:
  `refs/checkpoints/<exec>/<firing>/<attempt>`; the fetched run branch
  tip rides FETCH_HEAD. This is the ONLY place a failed run's work is
  reachable (`fabro-petri/src/checkpoint.rs`).
- **Origin (GitHub) → only SUCCESSFUL runs.** `run_publish`
  (`fabro-server/src/server/run_publish.rs`) pushes the exact final
  commit from the snapshot repo to the origin under
  `fabro/run/<run-id>` — terminal success with `[run.run_branch]`
  push only; that push is the PR basis. A failed or cancelled run
  pushes NOTHING: its branch never exists on the origin.
- **What each mechanism reads:**
  - fork / plain retry seed from the SOURCE's snapshot repository
    (`fabro_petri::fork` → `snapshot_repository()`) — this is why a
    retry continues at the checkpoint.
  - retry-on-latest's carry fetches `fabro/run/<source>` from the
    ORIGIN (`run_rebase.rs`) — structurally empty for failed sources
    (the work#1320 gap: the carry must fetch from the snapshot
    repository instead).
  - The PR pipeline reads the pushed branch of successful runs.

Consequence for anything that "carries" or "salvages" work: the
snapshot repository is the source of truth for in-flight and failed
runs; the origin only mirrors finished ones.
