# Build discipline (Phase 2)

Load before the first edit cell of any implementation work. Mechanical
gates, pin-power proofs, edit traps, Rust rules, vendoring, bench
directives, and verification recipes. Edit mechanics also live in
`mulch prime rust`.

## Design before code

- File the item's design (the grill outcome) into the tracker BEFORE
  any code exists — design decisions live in the tracker, never only in
  chat or the diff.

## Local build discipline

- Claim (`work update --status in_progress`), implement under the
  mechanical gates of the touched surface (Rust: rust-style-guide +
  the guideline pages covering the diff, loaded and NAMED before the
  first edit cell), verify with real commands, close with evidence.
- RECORDED KNOWLEDGE BINDS (retro sprint 95, operator decision
  2026-11-21): a recorded decision, grill outcome, or incapacity
  marker (a script header's UNUSABLE, an item's supersession note, a
  landed-but-unlanded-half title) binds until its recorded blocker or
  premise is VERIFIED resolved — check the blocker's state first
  (cheap: the item's state, the marker's issue), then act. Running
  the marked thing to "see if it works now" is the #1463 failure
  mode in miniature: the salvage script hung, the grill re-opened a
  decided space, and the operator asked why we circle. A grill over a
  space with a recorded decision CITES the record and grills only the
  delta; an unlanded named half gets its own open item at close time
  (never closed implicitly — the work#1463 lesson's structural half).
- CLOSE = SCOPE ACCOUNTED (the #1463 lesson, user decision 2026-11-21):
  before `work close`, re-read the item's title and body and account
  for every piece of its demand — landed (name where), deferred (name
  the follow-up item), or rejected (name the decision) — in the close
  reason. The close door never reads the body's prose format (work#1776
  rolled work#1552 back: prose is never machine-checkable evidence),
  so this accounting is the session's own discipline, not a gate; a
  demand too big for one honest close reason is MULTIPLE items with
  targeted dependency trailers instead. A close reason that verifies
  only the landed half is the #1463 failure mode: the probe landed, the
  title's "full serialization" vanished, and the absence surfaced three
  weeks later as a production storm.
- Run the touched tests IMMEDIATELY after each refactor edit, not at
  the end of the batch: three self-inflicted scanner bugs (two byte
  offsets, chain legs) each cost a hung 120s/20s test round; the unit
  test catches them in 0.02s.
- VERIFY ROUNDS RERUN THE FAILED SLICE ONLY: after a fix, rerun the
  failed tests plus their direct dependents — a full-suite or
  full-gate rerun where only one slice failed is a finding (sprint-90,
  user correction: "why 6 rounds — we agreed only failed tests get
  retested; test smarter").
- Slice arithmetic is the recurring trap: never pass an index computed
  against the FULL text into a walk that slices a SUFFIX — carry the
  absolute cursor beside the relative offset.

## Pin power is PROVEN, not assumed — RED FIRST

- RED FIRST is the standard loop: write the
  test/pin BEFORE the behavior exists and run it RED against the
  genuine absent-or-broken state — for a fix, the pre-fix tree IS the
  red state; for new functionality, stub only what must compile
  (types, enum fields, initializers) and leave the BEHAVIOR out so the
  test fails for the missing behavior, not for a compile error. Then
  implement minimally to green. The observed red run IS the pin's
  proof — no mutation needed.
- The mutation/restore proof (restore the PRE-FIX implementation, or
  mutate the new behavior, confirm RED, restore) is the FALLBACK for a
  test written AFTER its implementation already existed (inherited
  code, a late-added pin): it reconstructs the red the red-first loop
  would have shown. A "nearby" mutation of the new code can pass while
  the pin is blind — two variant mutations of one scanner survived;
  only the HEAD restore failed the run-level pin with the real
  symptom.
- When unsure about the loop's order or shape, LOAD the @tdd skill and
  follow it — do not improvise a variant (implement-then-test-then-
  mutate is the anti-pattern).
- A test added through an EXISTING harness must prove the input reaches
  the seam: one projection harness never wrote the run spec's
  `graph_source`, so the first engine-level pin was trivially green
  until the harness carried it.
- A sed-both-ways mutation restore must verify the pattern is UNIQUE in
  the file first (grep -c == 1, or anchor on surrounding context): one
  reverse sed rewrote a flag line in THREE sibling commands while
  restoring one and reddened unrelated ITs — caught only because the
  test filter matched them.
- Two sprint-60 pin traps: (a) a bare nu block `{ ... }` as a statement
  is a CLOSURE VALUE, never executed — a pin arm written that way reads
  as green while it never ran; executable arms need `do { ... }`.
  (b) A lenient shim (nu parses declared flags wherever they appear) is
  POSITION-BLIND and can never pin an argv grammar — pin CLI invocation
  shapes by driving the real script END TO END with the REAL binary
  against a dead server and asserting the failure is transport, not a
  clap parse error.

## Known failure-shape classes

- A NEW-flag IT failing with clap's "unexpected argument" is a FLAG-NAME
  mismatch until proven otherwise: clap derives `--<snake_case_field>`
  when no explicit `long =` is set, so a field `item_type` ships
  `--item-type` while tests, docs, and the agreed surface say `--type`.
  Compare the bare field name against the agreed flag BEFORE suspecting
  the harness or a stale binary.
- A pending snapshot for a NEW feature whose captured output is the
  FAILURE itself (error text, nonzero exit) means `cargo insta accept`
  baked the bug in: rewrite the snapshot to the intended behavior,
  never accept a failure-shaped snapshot of a new feature.

## Direct-fix verification recipe (before any push)

- Lint first (`just lint-nu` for nu), then DRY-RUNS — positive AND
  negative — each as its own shell call, exit codes read from the
  process (never behind a pipe: `$?` reads the last pipeline member,
  not the script). Nu interpolated strings treat `word:` before a `(`
  as a command call — reword such phrases; parse-clean does not mean
  run-clean.

## Fork and dependency wiring

- NEVER switch branches on a dirty index (2026-11-11, sprint 84: a
  checkout with a staged-new vendor tree DELETED it from disk — only
  the fork-branch export and the frozen patch saved the sprint).
  Commit first, or edit another branch's file through plumbing
  (GIT_INDEX_FILE=<temp> + read-tree + update-index --cacheinfo +
  write-tree + commit-tree + update-ref — never worktree or index),
  and freeze the sprint diff to a patch BEFORE any risky git
  operation: the patch is the recovery source.

- Delegated builds (the explicit-choice case): feed implementation items
  with pointers — files, trait seams, guideline pages.
- A fix on a forked dep repo is NOT shipped until every consuming
  workspace's Cargo.lock pins the new rev — `branch =` patch pins move
  only on `cargo update`; bump the lock in the SAME change. Patch BOTH
  crates of a multi-crate fork repo (a single entry splits shared
  traits into two copies and fails unification).
- SINCE ADR-0034 petri and pebble are VENDORED in-tree:
  the fix lives in `vendor/<name>`, the `[patch]` block resolves it by
  path, and the vendor tree IS the pin (`vendor/PINS.toml`,
  `just vendor-pins`) — no lock rev to bump. The tree is exported to
  the fork branch in the same change. The branch-pin/lock-bump half
  still governs the remaining git deps (lithos-llm, sandbox-driver,
  twins).
- DEPS ARE FINISHED ONLY WHEN COMMITTED AND PUSHED: fork-dep work left
  uncommitted or unpushed at session end strands every other machine
  that needs it (machine 1 had to park a takeover because machine 2's
  petri changes never left the local tree). See the dependency-finish
  standing rule and `reference/integrate.md`.

## Rust gates

- Rust work: read rust-style-guide's SKILL.md AND the guideline pages
  covering the diff in the SAME turn, before the first Rust edit cell;
  name the pages in the cycle report.
- Gate-repair pushes (fixing a RED dogfood-gate): verify with the FULL
  workspace program locally BEFORE the push — pinned-toolchain
  `cargo clippy --locked --workspace --all-targets -- -D warnings` plus
  the touched crates' `cargo nextest run --profile ci --no-fail-fast`.
  The gate aborts at the first failing crate and nextest at the first
  failing test, so later-crate breakage and further snapshot drift stay
  invisible through any number of 16-min CI rounds.
- Multi-agent limit: `cargo clippy` lints EVERY workspace member, so a
  sibling agent's uncommitted red crate blocks or masks your OWN lint
  verification locally. Then: message the sibling the exact lint + fix,
  fix yours by reading, and accept CI as the arbiter for the round —
  say so in the commit message.
- Edit-cell mechanics: Rust edit cells that INSERT an item before a
  documented function anchor on the item ABOVE (or the previous item's
  closing brace), never on the target's `#[must_use]`/`fn` line — the
  doc comment sits above that line and the insert lands BETWEEN doc and
  fn, hijacking the doc. Rust line-continuations written THROUGH
  Python MUST use raw strings or doubled backslashes: a single `\`
  before the newline glues the next line's indentation INTO the literal
  as mid-sentence spaces. Pin full user-facing refusal strings in tests,
  not just their prefixes.

## Web gates

- Web work (`apps/fabro-web`): `bun run typecheck` and `bun run test`
  are necessary and not sufficient — they prove the mapping, never what
  the operator sees. Before the commit, open the changed view in a
  browser on the local stack (`http://127.0.0.1:32276`, the
  agent-browser skill) and look at it: one screenshot of the changed
  surface, named in the cycle report. No stack up: say so in the report,
  and the PR names the look as still owed. (Sprint 104: two table
  complaints arrived after a web PR that was tested but never looked
  at.)
- OPERATOR-FACING UI SHAPE DECISIONS ARE GRILL-MANDATORY BEFORE THE
  FIRST COMMIT (operator directive 2026-12-05, the deletable-badge
  rework): column vs badge, placement, sortability, cell rendering —
  the design record's wording ("the runs list badge") is NOT the
  operator's final word on rendering; ask. The merge gate is the
  operator's screenshot GO: build → screenshots → operator GO → merge.
  Without the visual GO the feature ships twice (the #809 badge landed
  in the title cell; the operator wanted a sortable column). The UI
  review seat includes a whole-view pass: the changed view rendered
  whole, the NEW elements checked against the EXISTING elements of that
  view for redundancy (a diff-scoped seat sees the new badge, never the
  old chip it duplicates).

## Loop assets

- The SANDBOX CLI IS THE RELEASE, not the checkout (work#1978): the
  toolchain image installs the pinned release binary, so a loop asset
  (workflow, prompt, lane script) may only call CLI verbs the LATEST
  RELEASE carries — or it must feature-detect up front
  (`fabro <verb> --help` exit-code probe; work_channel's
  `verb-supported`) and take a LOUD fallback path, never a silent
  skip. A trunk-newer verb in a lane script is a deployment-coupling
  bug even though it parses on the dev host: the stage discovers it
  mid-run and the fail-open convention turns it into a quietly
  skipped guard. Detect first, degrade loudly.
- Deterministic-script-first: a prompt clause requiring judgment over
  mechanical data becomes a script that prints a verdict
  (`.fabro/scripts/`, `just lint-nu` for new nu scripts; prompts keep
  only the call + verdict routing). Never write and execute an edited
  script in one shell call.
- Every `.fabro/workflows/**` change lands with a bench surface in the
  fabro-test repo that exercises it — a
  dedicated probe/scenario, or an existing row that provably drives the
  changed asset. The cycle report names the surface; a change without
  one files the fabro-test follow-up in the same session.
- BENCH PHILOSOPHY: targeted single-aspect
  probes that compose — the real lane graphs are deliberately NOT bench
  material (they need items + LLM stages). Compose aspects rather than
  replaying whole lanes: a graph shape against its fold, an environment
  property against the arms that depend on it, an invocation grammar
  against the runtime CLI. NEVER rerun the full bench to verify a
  targeted fix: the full bench is a WINDOW GATE — it runs once per
  stack/payload state, at deploy windows. Verifying a fix means
  driving the facet: `just probe NAME` (table probes) or
  `nu scripts/drive-<facet>.nu` (facet drivers). A new facet ships
  with its single driver in the same land. Mechanical backstop
  (fabro-test): workbench.nu refuses a rerun within 60 minutes of the
  last full round without FULL_BENCH=1 — `just bench-full` is the
  deliberate door.
- BENCH CROSS-CHECK VIA PLATFORM LOGS:
  after every test round — bench, probe, or supervised lap — query the
  log platform for the window's WARN/ERROR and reconcile the patterns
  against the green table. Green tests are only one side of the coin;
  the log side names what the asserts never saw. Query mechanics live
  in mulch and the rootprint skill.

## Re-arm and laps

- RE-ARM IS A RELIABILITY CHAIN, NEVER A DEFAULT: a line re-arm (scheduler/automation re-enable) is the
  user's explicit call, following the same chain every time — the named
  blocker items are landed, ONE manual supervised lap per lane has run
  green (each log-cross-checked), and only then the user decides. The
  concrete blocker list of the moment lives in the tracker/handoff,
  never in this skill.
- Probe rigs: workspace-relative hook/stage scripts resolve against the
  RUN TARGET checkout — land the probe on the target branch first or
  create with `--target OWNER/REPO@<probe-branch>`. Nu verify scripts
  get positive AND negative dry-runs before any run.
- `just up` ships the working tree into the local image: run it from a
  landed/clean state. A handoff's stack claim is verified
  (`.../install/session`: 401 = unconfigured, 404 = configured).
