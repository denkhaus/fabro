# AGENTS.md

This file provides guidance to coding agents when working with code in
this repository. It is the single steering file (no `CLAUDE.md` twin).

## Communication conventions

- **WRITTEN LANGUAGE: English — always, everywhere (ADR-0033, user
  directive 2026-10-24).** Chat replies are German; every written
  artifact is English. This is a review gate, not a preference.
- Scope: ALL written artifacts of the line, in EVERY repo (fabro,
  fabro-test, fabro-tofu, ...): docs, ADRs, READMEs, catalogs like
  FACETS.md, code comments, workflow prompts and prompt comments, seed
  titles/descriptions/notes, commit messages, PR titles/bodies, review
  notes, tracker comments.
- File language never licenses drift: a German file does not permit
  German additions — add English, and translate the whole file in the
  same change (no mixed-language files; 2026-10-24 fabro-test incident:
  bench docs were extended in German because the file was German).
- Sole exemption: test DATA whose purpose is non-English model output
  (e.g. a prompt that deliberately asks the model to answer in German).
  Exemptions are named in the artifact.
- Enforcement: the iterate and integrate-and-deploy skills check
  language in their
  review phases; a German artifact in a reviewed diff is a finding.
- Every time stated in a chat reply is Europe/Berlin (user directive
  2026-10-22); convert UTC/server times before reporting.

## Tool quirks

- The harness `edit_file` tool silently fails to match any `old_string`
  containing a backtick (work#1467) — the wrapping happens in the agent
  harness, not in repo content. Anchor edits on backtick-free lines:
  split the replacement into two backtick-free edits, or rewrite the
  whole file with `write_file` for template-literal-heavy spots.
- Every `edit` call carries `path`, `oldString` and `newString`; build
  those three keys first, then the optional ones. After an edit block
  that reported failures, read `git status` before continuing: the
  calls that did not fail are already applied.
- WORKTREES GO THROUGH WORKTRUNK (user directive 2026-11-29): every
  isolated-tree operation — creating one for a subagent or parallel
  work, merging, removing — runs through the `wt` CLI (the worktrunk
  skill): `wt switch --create <branch> --no-cd`, `wt remove <branch>`.
  Never the harness's worktree_create/worktree_remove tools and never
  hand-rolled `git worktree add` — both bypass wt's paths, hooks, and
  state. "@worktrunk" in a user prompt names exactly this tool.

## Build and test commands

One-shot verification: `just verify [stage]` (scripts/verify.nu)
chooses fmt + clippy + the right test slice for every crate the diff
touched from the stage (implementer/tester/…; an explicit argument
overrides the FABRO_STAGE env) — prefer it over hand-chaining the
commands below.

### Rust
- `cargo build --workspace` — build all crates
- `cargo nextest run --workspace` — run all unit tests
- `cargo nextest run -p fabro-server` — test a single crate
- `cargo nextest run -p fabro-workflow -- test_name` — run a single test
- `set -a && source .env && set +a && cargo nextest run --workspace --profile e2e --run-ignored only` — run all E2E live tests (requires credentials in `.env`, see `.env.example`)
- `set -a && source .env && set +a && cargo nextest run -p fabro-llm --profile e2e --run-ignored only` — run E2E tests for a single crate
- `cargo +nightly-2026-04-14 fmt --check --all` — check formatting (pinned nightly required for rustfmt config; CI uses the same date)
- `cargo +nightly-2026-04-14 fmt --all` — auto-format
- `cargo +nightly-2026-04-14 clippy --workspace --all-targets -- -D warnings` — lint (CI runs nightly clippy to match; install with `rustup toolchain install nightly-2026-04-14 --profile minimal --component clippy,rustfmt`)
- `just vendor-pins` — verify the vendored fork snapshots (content hash, tree sha, path resolution)
- `cd vendor/petri && cargo nextest run --locked -p petri-attractor-steps` — a vendored fork crate's own suite (own workspace, `--locked`)

macOS note: if `cargo nextest run` fails with `Too many open files (os error 24)` / `EMFILE`, raise the shell's soft FD limit before running tests, for example `ulimit -n 4096 && cargo nextest run --workspace`. Some terminals and inherited agent sessions start with `ulimit -n 256`, which is too low for the shared CLI test daemon under parallel nextest load.

### TypeScript (fabro-web)
- `cd apps/fabro-web && bun run dev` — rebuild web assets on change for the Rust server; refresh the browser manually
- `cd apps/fabro-web && bun run test` — run tests
- `cd apps/fabro-web && bun run typecheck` — type check
- `cd apps/fabro-web && bun run build` — production build (writes to `apps/fabro-web/dist/` only; does NOT update the bundled SPA that ships in the Rust binary)
- `cargo dev build [-- <cargo args>]` — refreshes the embedded SPA assets from the production build, verifies SPA asset budgets, and then runs `cargo build` with forwarded args. The embedded assets are gitignored except for `.gitkeep`; use this when building a Rust binary that should include a populated SPA bundle. `bun run dev` for local development is unchanged because debug builds prefer `apps/fabro-web/dist/` on disk via the server fallback.

### Docker image
- `cargo dev docker-build` — builds the local Docker image from the current tree using the release pipeline's cargo-zigbuild approach. Honors `--arch amd64|arm64`, `--tag <name>` (default `fabro-sh/fabro`), `--compile-only` (stages `tmp/docker-context/<arch>/fabro` without `docker build`), and `--dry-run` (prints the Docker commands without running them). Prefer this over writing a throwaway Dockerfile; the release pipeline, `Dockerfile`, and this command share the same binary layout.

### Docker sandbox provider
- Docker is the default runtime sandbox provider from `defaults.toml`. The Fabro process must have a working Docker client environment (`DOCKER_HOST`, socket access, Docker Desktop behavior, TLS settings, groups/permissions, and any remote daemon policy are operator responsibilities).
- The packaged compose service mounts `/var/run/docker.sock` so the server can create sibling run containers on the host daemon. This is host-root-equivalent under Docker's security model; only use it in the trusted, single-tenant deployment model described by the sandbox code/docs.
- Fabro no longer clones a repository into a sandbox: the engine prepares
  every run's checkout. `CloneRequest` still travels beside the sandbox spec
  so the run record names the origin and branch; fabro validates it (a pin
  needs a branch, a non-GitHub origin needs `skip_clone`) and refuses a
  request that asks for a clone. Preflight and `fabro exec` initialize
  sandboxes with `CloneRequest::none()`, which creates an empty workspace.

### Release automation
- `cargo dev release` — creates the next stable release tag. Use `cargo dev release --nightly` for a nightly prerelease. Use `--dry-run` to print planned commands without mutating git or running Cargo, `--skip-tests` only after running the release-mode smoke yourself, and `--release-date YYYY-MM-DD` or `FABRO_RELEASE_DATE` for deterministic version computation.

### Marketing site (apps/marketing)
- `cd apps/marketing && bun run dev` — start Astro dev server
- `cd apps/marketing && bun run build` — production build
- `cd apps/marketing && bunx vercel --prod` — deploy to Vercel (project: website, domain: fabro.sh)

### Dev servers
1. `fabro server start` — starts the Rust API server (demo mode is per-request via `X-Fabro-Demo: 1` header)
2. `cd apps/fabro-web && bun run dev` — rebuilds web assets on change; refresh the browser manually
3. Mintlify docs dev server (requires Docker — `mintlify dev` needs Node LTS which may not match the host):
   ```
   docker run --rm -d -p 3333:3333 -v $(pwd)/docs/public:/docs -w /docs --name mintlify-dev node:22-slim \
     bash -c "npx mintlify dev --host 0.0.0.0 --port 3333"
   ```
   Then open http://localhost:3333. Stop with `docker stop mintlify-dev`.

Before diagnosing 404s or "Invalid run ID" answers from a long-running local stack: `fabro version --server <url>` shows client vs server build identity — the stack is often just older than the route you just built (sprint-74: a two-day-stale stack ate `/runs/queue`). `/health` is deliberately build-free; the version command is the skew check.

## Fabro CLI: operating the production line

**CLI verbs first, raw HTTP never.** The verbs refresh OAuth tokens
themselves and enforce the validation doors; a hand-rolled `curl` hits
stale-token 401s and can bypass both (incidents: the sprint-86 session
401s, and a 2026-11-13 raw `PUT /automations` replace where
`fabro automations unpause` existed all along). Read verbs in agent and
script contexts carry `--json` (or set `FABRO_JSON=1`): the table render
is the human format, never the parsing format. Read the OpenAPI spec to
understand a door — drive it through the verb.
The targeted build uses the goal override:
`fabro run develop --goal "Work denkhaus/work#<n>: claim it, implement,
gate, review, exit"` names the item verbatim (the planner reads the goal
as its spec and claims exactly that item; `--goal-file` reads longer
goals from a file). The automation fire stays item-blind.

- Server targeting depends on the context you run in. On the host or a
  bench (an interactive shell outside a run): pass
  `--server https://mirtuell.net` explicitly (bench hygiene rule — never
  rely on `FABRO_SERVER` there). Inside a run sandbox, `FABRO_SERVER`
  names the run-channel socket (ADR-0035, `/run/fabro/channel.sock`) the
  CLI must target: pass `--server "$FABRO_SERVER"` or omit `--server` so
  the CLI picks the channel up — pointing a sandbox shell at
  `https://mirtuell.net` fails with "Authentication required" (no auth
  store there). If the installed CLI is older than
  the tree, use the tree build: `./target/debug/fabro …`.
- **Work items** (the tracker, ADR-0032 — full conventions in
  `docs/agents/issue-tracker.md`): `fabro work list|show|create|close|lane|
  radius|comments|claims|release`. Bodies travel via `--body-file -`, never the
  command line; `close` wants `--reason`, `lane` is the ownership switch,
  `release` frees an item's live claims (the run end is claim-blind —
  denkhaus/work#1774).
  Seating: `--server` belongs to the `work` facade (`fabro work --server
  X show ...`), `--project fabro` belongs to each verb AFTER the verb
  (`fabro work --server X show --project fabro 1693`, `fabro work
  --server X close --project fabro 1704 --reason "...") — a verb-level
  `--server` or a facade-level `--project` refuses.
- **Gears** (the schedule automations): `fabro automations
  list|show|unpause|pause|set-schedule|fire|status|breaker|delete`. The
  schedule enabled flag is the authoritative pause state; `status` shows
  fire drift.
- **Adjudication state**: `fabro run queue [--field merge|closable]
  [--workflow develop] [--requires merge=enabled]` — the adjudicator's and
  merger's worklists.
- **Runs**: `fabro ps [-a]` lists runs; `fabro events <run> --pretty
  [--tail N] [--since 42m]` is the diagnosis entry point;
  `fabro inspect <run>` for detail.
- **Observations**: `fabro observation list --run-id <id>` — a run's
  observation records (the read door, ADR-0039).
- **Auth/skew**: `fabro auth status` before blaming the server;
  `fabro version --server <url>` for client/server skew.

## API workflow

The OpenAPI spec at `docs/public/api-reference/fabro-api.yaml` is the source of truth for the fabro-api HTTP interface.

`--server` is NOT global — each facade seats it differently: `work`/`observation` at the facade level (`fabro work --server X radius …`), `automations` at the facade level (`fabro automations --server X list`), the `run` verbs and `model` at the verb segment (`fabro run queue --server X`, `fabro model list --server X`). Never append it blindly; `.fabro/scripts/lib/work_channel.nu`'s argv builders own the shapes.

1. Edit `docs/public/api-reference/fabro-api.yaml`
2. `cargo build -p fabro-api` — build.rs regenerates Rust types and client via progenitor
3. Write/update handler in `lib/apps/fabro-server/src/server.rs`, add route to `build_router()`
4. `cargo nextest run -p fabro-server` — conformance test catches spec/router drift
5. Edit the spec LINE-BASED inside the named schema: property blocks
   recur verbatim across schemas (a text anchor matched `RunProjection`
   and a server settings schema before it matched `Run`), and the
   conformance test is the net that catches the miss one build later.
6. `cd lib/packages/fabro-api-client && bun run generate` — regenerates TypeScript Axios client

7. Required-field change → sync sibling crates' mock JSON builders
   (denkhaus/work#1773): adding or removing a REQUIRED field in a
   response schema triggers a repo-wide search of hand-written mock
   JSON builders, anchored on a sibling field name of that schema — the
   proven search: grep all test code for `residualRadius` finds every
   `WorkItemCloseResponse` mock in one search. `just verify` enforces
   this via `scripts/lint-api-mock-sync.nu` (the api-mock-sync lane):
   a mock mentioning the sibling but missing an added field, or still
   carrying a removed one, fails the implementer lane — update every
   fixture it names. The generated TS client is the generator's concern
   (step 6), not this one.

### API type ownership

- Treat OpenAPI as the source of truth for the wire contract, not as the automatic owner of Rust types.
- Before adding or keeping a generated schema type, search the workspace for an existing hand-written Rust type with the same product meaning.
- If the schema and an existing Rust type have the same semantics and serde shape, reuse the existing type via `lib/foundation/fabro-api/build.rs` `with_replacement(...)` instead of generating a parallel API type.
- If two types are close but not identical, prefer proposing changes that align them into one canonical type rather than accepting small drift. It is usually better to iterate the API now than to create permanently split Rust/API types.
- Keep a separate API DTO only when the API is intentionally a projection, summary, or presentation-specific view of internal state. In that case, give it a distinct API-facing name instead of reusing the internal concept name.
- Treat `ApiFoo` aliases and `foo_to_api` / `foo_from_api` adapters as a smell unless they represent a real semantic boundary. They should not exist only to bridge accidental duplicate types.
- If a type is shared across crates and is part of the core product vocabulary, move it to a shared crate first, then make `fabro-api` reuse it.
- For every new `with_replacement(...)`, add a `fabro-api` test that proves type identity and JSON parity with the OpenAPI schema.
- A struct nested ONLY inside a replaced type gets no generated type (progenitor emits nothing for it: `RunSize`, `RunObservationCounts`), so it gets no `with_replacement` entry; its parity is proven by the parent's JSON test.

## Test support boundaries

Test-only helpers, fixture constructors, fake credentials, in-memory stores, panic-heavy setup code, and test environment shims must not be exposed from production modules or linked into normal builds.

Running a single `fabro-server` integration test by name requires the feature flag spelled out: `cargo nextest run -p fabro-server --test it <name>` fails with "target `it` requires the features: `test-support`". The working invocation is `cargo nextest run -p fabro-server --features test-support --test it <name>`. `just verify` derives this correctly for the workflow's stages; a hand-run focused proof (e.g. a wrapped per-criterion check) must carry the flag itself.

Put shared test helpers in a dedicated `test_support` module gated behind tests or an explicit feature:

```rust
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
```

If another crate's tests need those helpers, enable the feature only through a dev-dependency using Cargo's dual-listing pattern:

```toml
[dependencies]
fabro-server = { path = "../fabro-server" }

[dev-dependencies]
fabro-server = { path = "../fabro-server", features = ["test-support"] }
```

Do not enable `test-support` in default features, production dependencies, release builds, or binaries.

Use names that make the boundary obvious: `test_app_state`, `test_store_bundle`, `test_auth_mode`, and similar. Avoid production-looking names such as `create_app_state` for test fixtures. `#[doc(hidden)]` is not a substitute for feature-gating; hidden public APIs still compile, link, and can be used accidentally.

Before merging changes that add or move shared test helpers, verify:

- `cargo build --workspace` succeeds without `test-support`
- relevant tests compile and run with `test-support`
- `rg -n "create_app_state|test-only-name"` does not show production call sites
- release/debug artifacts do not contain fake secrets, fixture tokens, or test helper symbols when built without `test-support`

Fork-only pin files (`lib/**/tests/fork_*.rs`, `lib/**/src/**/fork_*.rs`) are ordinary regression tests; most carry the only behavior coverage their feature has. The two-pin TOUCHPOINTS rule is RETIRED (ADR-0043): no registry, no per-feature bookkeeping. Presence pins remain in force only at VENDOR seams — a feature living inside `vendor/{petri,pebble,sandbox-driver}` may keep a fork-only presence test asserting it survives the vendor seam (a `just vendor import` from a wrong fork state rewrites `vendor/PINS.toml` cleanly and would silently drop the feature).

## Architecture

Fabro is an AI-powered workflow orchestration platform. Workflows are defined as Graphviz graphs, where each node is a stage (agent, prompt, command, conditional, human, parallel, etc.). Petri, the workflow engine, admits a workflow at create and executes every run. Two crates import it: `fabro-petri` (the engine adapters) and `fabro-dot` (Petri's DOT parser, for reading a graph's shape and file references).

### Rust crates (`lib/apps/`, `lib/components/`, and `lib/foundation/`)

The workspace members globs in the root `Cargo.toml` (`lib/apps/*`,
`lib/components/*`, `lib/foundation/*`) are the authoritative listing —
`ls lib/components/` beats this map whenever they disagree. The map
below seats the crates an agent names most (the big platform crates
live under `lib/components/`, the foundational ones under
`lib/foundation/`):

- **fabro-cli** (`lib/apps/`) — CLI entry point. Commands: `run`, `exec`, `serve`, `validate`, `parse`, `cp`, `model`, `doctor`, `install`, `ps`, `system prune`. Reading a run's timeline (the diagnosis entry point): `fabro events <run> --pretty [--tail N] [--since 42m]`
- **fabro-server** (`lib/apps/`) — Axum HTTP server. Routes for runs, sessions, models, completions, usage. SSE event streaming. Demo mode via header
- **fabro-mcp-server** (`lib/apps/`) — Fabro's own MCP server (`fabro mcp`): the run tools for external agents
- **fabro-spa** (`lib/apps/`) — the SPA bundle the server embeds
- **fabro-workflow** (`lib/components/`) — Fabro's platform half of a run: creates a run around Petri's admission (the run's display graph is read off the admitted graph), archives, forks and retries runs, and holds the run tools and the pull request pipeline. Compilation and execution are Petri's, through `fabro-petri`
- **fabro-dot** (`lib/components/`) — The workflow graph as written, read through Petri's DOT parser: its name, goal, node and edge counts, and the files it references (`import`, `stack.child_workflow`, `@file` prompts, the goal). The bundler and the workflow-version store walk references through it; `fabro-graphviz` re-emits Fabro DOT for Graphviz through it
- **fabro-petri** (`lib/components/`) — Fabro's adapters over Petri, the workflow engine: the one crate that imports the Petri packages (tracking Petri `main`; see the workspace `Cargo.toml`), holding the run store over SQLite and the platform adapters
- **fabro-work** (`lib/components/`) — the tracker abstraction: the `TrackerProvider` seam, the claim ledger store, work projects (ADR-0032). Its tables — work projects, claims, observation links — live in the work store, a store beside the platform records: a query that joins both reads an empty table; count or read them separately (the retention gate's split)
- **fabro-store** (`lib/components/`) — the platform-records store over SQLite (observations, projections)
- **fabro-tool** (`lib/components/`) — the run tools (`fabro_work_next` &c.) the engine grants to agent sandboxes
- **fabro-llm** (`lib/components/`) — Unified LLM client with providers: Anthropic, OpenAI, Gemini, OpenAI-compatible, plus retry/middleware/streaming
- **fabro-github** (`lib/components/`) — GitHub App auth (JWT signing, installation tokens, PR creation)
- **fabro-slack** (`lib/components/`) — Slack integration (socket mode, blocks API)
- **fabro-checkpoint** (`lib/components/`) — Git checkpoint author identity and commit trailers
- **fabro-graphviz** (`lib/components/`) — SVG rendering of workflow graphs through the vendored Graphviz (`graphviz-sys`)
- **fabro-types** (`lib/foundation/`) — the shared product vocabulary (types both server and API reuse; the with_replacement seam)
- **fabro-api** (`lib/foundation/`) — Auto-generated Rust types and reqwest HTTP client from OpenAPI spec (build.rs + progenitor)
- **fabro-telemetry** (`lib/foundation/`) — CLI analytics (Segment) and crash reporting (Sentry), with anonymous IDs, command sanitization, and detached subprocess delivery
- **fabro-util** (`lib/foundation/`) — Shared utilities (redaction, terminal formatting)

### TypeScript (`apps/` and `lib/packages/`)
- **apps/fabro-web** — React 19 + React Router + Tailwind CSS frontend, bundled by a custom Bun script (`apps/fabro-web/scripts/build.ts`), not Vite
- **lib/packages/fabro-api-client** — Auto-generated TypeScript Axios client from OpenAPI spec

### Key design patterns
- **Direct sandbox access** — Petri creates every run sandbox through the sandbox driver and records its provider, id and working directory on the run (`RunSandboxInstance`); every Docker and Daytona sandbox carries the `petri.run` label. The server reaches a run's sandbox (the sandbox tab, Run Files, terminal, SSH, preview URLs, VNC, `fabro cp`, Ask Fabro) through `fabro-server/src/sandbox_access.rs`: it connects the record's provider itself, keys ownership on `petri.run`, and works on the driver's `Arc<dyn Sandbox>` facets (exec, filesystem, search, git, pty). Deleting a run deletes its sandboxes through Petri's lease ledger (`fabro_petri::prune`, what `petri sandbox prune` does), not through a provider call of Fabro's own. Pebble's tools run over the sandbox through pebble's own `sandbox_driver` module (`SandboxEnvironment`, the `sandbox-driver` feature), with `fabro_redact::SecretRedactor` as the redactor; Fabro keeps no sandbox adapter of its own. There is no fabro-side sandbox trait; tests use `pebble_coding_agent::sandbox_driver::test_support::MockSandbox` over the driver's scripted doubles.
- **Graphviz graph workflows** — Stages and transitions defined as Graphviz graph attributes
- **OpenAPI-first** — `fabro-api.yaml` drives Rust type + client generation (progenitor) and TypeScript client generation (openapi-generator)
- **Checkpoint/resume** — Workflows can be paused, checkpointed, and resumed
- **Exact tool descriptions** — A run tool's description (`tool_definition` in `fabro-tool`) is the contract every workflow reads, so it states every hard limit the server enforces for that tool in testable terms (what is limited, the bound, what the server does beyond it). A bound that is a named constant is formatted from the constant, never typed into the prose a second time. No instruction in a description may read as inviting a violation, and a prompt may refer to a rule but is never the only place it lives (denkhaus/work#1837)

### Engine knows no project workflow (ADR-0052)

- **Fabro is a multi-project tool.** A project defines any workflow in any
  constellation. The engine (`lib/**`, `apps/**`) never references a
  workflow of a project by name: no slug table, no allowlist, no constant.
- **Everything is a declaration.** What a workflow needs from the engine —
  when a scheduled fire is skipped, which fields its runs may write, which
  doors they may use — is declared in the workflow definition
  (`workflow.toml`) or the project definition (`project.toml`).
- **Dogfooding is a special case, never a license.** Fabro develops itself
  with its own workflows (the merger, the adjudicator, the triager, develop).
  They exist only in this project. A change that makes the engine know one of
  them is a regression, not a shortcut. Engine work for Fabro's own line is
  always a capability plus a declaration in `.fabro/`.
- **In a design, "the engine knows workflow X" ends the discussion.** Redesign
  it as a declaration. In a diff, a project workflow name as a literal in
  engine code is a review finding.

## Strategy docs

When working in an area covered by a strategy doc, read the relevant document
**before** making changes:

- **`docs/internal/logging-strategy.md`** — read when adding `tracing` calls (`info!`, `debug!`, `warn!`, `error!`), working on error handling paths, or adding new operations that should be observable
- **`docs/internal/events-strategy.md`** — read when adding a platform record kind, changing the projection fold or the run stream, or writing a consumer that matches on stream items
- **`docs/internal/testing-strategy.md`** — read when adding or reorganizing tests, choosing between unit vs `tests/it`, deciding whether a test belongs in `cmd` vs `workflow` vs `scenario`, or deciding how to structure snapshots and fixtures
- **`docs/internal/server-secrets-strategy.md`** — read when adding or changing server-level secrets, startup validation, install-time secret persistence, or subprocess env inheritance/scrubbing
- **`docs/internal/migrations-strategy.md`** — read when adding or changing temporary compatibility migrations, startup/file rewrites, migration runners, backups, or removal deadlines
- **`docs/internal/error-handling-strategy.md`** — read when changing error types, using `anyhow`/`thiserror`, adding `.map_err(...)`, converting errors to `String`, changing API error responses, or touching CLI/miette/log/telemetry error rendering
- **`docs/internal/react-effects-policy.md`** — read when adding or refactoring React effects in `apps/fabro-web`; direct `useEffect` calls should be avoided in component code

## Vendored fork crates (petri, pebble, sandbox-driver)

`vendor/petri`, `vendor/pebble`, and `vendor/sandbox-driver` are in-tree
SNAPSHOTS of the `denkhaus/petri`, `denkhaus/pebble`, and
`denkhaus/sandbox-driver` fork branches (`fabro`), consumed
through the path `[patch]` blocks in `Cargo.toml` (ADR-0034; the
sandbox-driver fork carries the build-diagnostics enrichment,
work#1253). The fork
repositories stay the history archive and the upstream-PR vehicle; this
repository carries no fork history.

- Provenance is `vendor/PINS.toml` (fork_sha, tree_sha, content_sha256,
  files, crates). `just vendor-pins` verifies it and fails when the tree
  drifts from the recorded snapshot or when a patched crate silently
  resolves from a git source again.
- Sync: `just vendor status` (drift, no clone), `just vendor import <name>`
  (fork tip → tree + PINS), `just vendor export <name> 'message…'`
  (tree → one fork commit, pushed; the message is the third positional
  and shell-safe since the work#1522 vendor-recipe fix).
  `just vendor export <name> 'message…' --dry-run` previews the export
  and never commits or pushes; the flag is forwarded as a flag
  (denkhaus/work#1866 — it used to become the commit message). One managed
  clone per fork lives at `tmp/vendor/<name>` (gitignored, created on
  demand).
- The vendored workspaces are their OWN workspaces
  (`workspace.exclude`): their feature graph and lockfile never unify with
  fabro's. Run their suites with `--locked`; a run that rewrites a vendored
  lockfile is content drift, not a test run.
- A vendored change is exported in the same change that needs it (the
  ADR-0027 dependency-finish rule). A vendor bump is one commit: tree +
  PINS section + `Cargo.lock` when the graph moved.
- The toolchain image cooks `vendor/` from the repository itself
  (ADR-0042: the engine builds it at run initialization, the checkout is
  the context), so a vendored edit reaches the cook with no GitHub auth
  and no staging step.

## Shell quoting in sandbox code

When interpolating values into shell command strings (in `fabro-workflow`), always use the `shell_quote()` helper (backed by `shlex::try_quote`). Never use manual `replace('\'', "'\\''")` or unquoted interpolation. This applies to file paths, branch names, URLs, env vars, image names, glob patterns, and any other user-controlled input assembled into a shell script.

## Rust import style

- **Types** (structs, enums, traits): import by name — `use crate::outcome::Outcome;`
- **Functions**: import the parent module, call as `module::function()` — `use fabro_workflow::operations; operations::create(...)`
- **No glob imports** in production code (`use foo::*`); globs are fine in test modules and preludes (clippy `wildcard_imports` enforces this — do not re-check by hand).

## Enum string/int conversions (strum)

For any enum where a variant maps to a fixed string or integer, derive it with `strum` instead of hand-writing `impl Display`, `impl FromStr`, `as_str()`, `fn all()`, or `const ALL: &[Self]`. Hand-written variant→string maps drift across the three impls on every rename.

- `strum::Display` replaces hand-written `impl fmt::Display` whose body is a match over string literals.
- `strum::EnumString` replaces hand-written `impl FromStr`. The `Err` type becomes `strum::ParseError` — adjust callers that assumed `Err = String`.
- `strum::IntoStaticStr` replaces `impl From<E> for &'static str`. When an existing `as_str(self) -> &'static str` is on the public API, keep it as a one-line wrapper: `pub fn as_str(self) -> &'static str { self.into() }`.
- `strum::EnumIter`, `strum::VariantArray`, `strum::VariantNames` replace hand-written `fn all()` / `const ALL` / `&[&'static str]` arrays. Do NOT use these if the hand-written list intentionally excludes variants (e.g. `Provider::ALL` skips `OpenAiCompatible`).
- `strum::FromRepr` replaces `fn from_u8`/`from_i32`. Note: it returns `Option<Self>`, so don't adopt it when the existing conversion has a `_ => default` fallback — that's a behavior change, not a cleanup.

Align strum with serde. When the enum also derives `Serialize`/`Deserialize` with `#[serde(rename_all = "...")]`, add the matching `#[strum(serialize_all = "...")]`. For variant aliases, use `#[strum(to_string = "canonical", serialize = "alias")]` — strum picks the last `serialize` for `Display`/`IntoStaticStr` otherwise, so `to_string` is needed to pin the canonical form.

Skip strum when parsing is fuzzy (URL/path detection, structured IDs, multi-token formats), when a variant carries a `String` catch-all, or when `Display` does dynamic formatting.

## Snapshot tests (insta)

Many CLI tests use `insta` inline snapshots. When a snapshot needs updating:

1. Run `cargo insta pending-snapshots` to list what changed
2. Verify each pending snapshot is expected
3. Run `cargo insta accept` to accept all, or `cargo insta accept --snapshot <path>` for a specific one
4. Run `cargo insta pending-snapshots` again — done means an EMPTY
   list (plain accept can silently take only one of several pendings)

Never run `cargo insta accept` without first checking what's pending — it accepts *all* pending snapshots, which may include unrelated changes.

## Testing workflows

- `fabro run <name>` — run a workflow by name (resolves `.fabro/workflows/<name>/workflow.toml`), e.g. `fabro run repl`
- `#[e2e_test(twin, live("VAR"))]` — dual-mode test that runs against twin-openai or real API. `#[e2e_test(twin)]` for twin-only tests (e.g., scripted failures). `#[e2e_test(live("VAR"))]` for live-only tests requiring secrets. `#[e2e_test()]` for sandbox tests with no API deps. Behavior is controlled by `FABRO_TEST_MODE` (`live`, `strict`; default is `twin`), and `cargo nextest run --profile e2e ...` implies `strict`. Use `fabro_test::e2e_openai!()` in twin/dual-mode tests to get `(base_url, api_key)`.
- Local test HTTP clients must use `.no_proxy()`. Prefer shared helpers like `fabro_test::test_http_client()` or crate-local equivalents instead of `reqwest::Client::new()`, bare `Client::builder().build()`, or `reqwest::get(...)`.
- This is not cosmetic: macOS proxy discovery adds hidden startup overhead to repeated localhost reqwest clients and can surface as misleading nextest timeouts.

## Agent skills

### Issue tracker

Work items in project `fabro` on the production server (tracker repo `denkhaus/work`), driven by the `fabro work` CLI — `.seeds` is retired. See `docs/agents/issue-tracker.md`.

### Triage labels

The five triage roles map onto the label standard (`prio:pN`, `type:*`, `lane:*`; wontfix = close, not label). See `docs/agents/triage-labels.md`.

### Domain docs

Single-context: `GLOSSARY.md` at the root, ADRs in `docs/adr/` (one series: lab-branch era 0001–0031, denkhaus line 0032+). See `docs/agents/domain.md`.

### Run checkout pipeline

Who prepares a run's checkout (platform worktree → engine pack → sandbox), where the run branch comes from, and how environments select. Read `docs/agents/checkout-pipeline.md` before touching run creation, fork/retry, worktree preparation, or toolchain cooking.

### Sprint ledger

`iterate-state.json` (repo root) is the iterate-cycle ledger; rotated-out sprints live in `iterate-state-archive.jsonl`. A sprint close is ONE command — `echo "<the sprint note>" | nu scripts/sprint-close.nu <N> [--ran-code-review] [--ran-arch-review] [--ran-rust-security]` (repo root, after the sprint's last substantive commit): it appends the record, rotates, and prints the next close's gates plus the commit-message skeleton. Gate arithmetic alone: `just gates [N]` — %2 code review, %3 architecture review, %5 rust-security review. Never compute the gates by hand.
