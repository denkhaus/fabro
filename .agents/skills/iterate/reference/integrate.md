# Integration mechanics (Phase 5)

Load at Phase 5. Commit ceremony, tracker-write traps, push policy,
deploy windows, toolchain pins, fork releases, and bench landing.

## Commit ceremony

- Commit code (plain `git add <files>` + `git commit -F <msg-file>`)
  BEFORE tracker mutations land. The message travels through a FILE,
  never through a shell variable — and the file is written and read
  back THIS session (a stale leftover message file once committed under
  the wrong message; amend caught it pre-push). Write /tmp/msg.txt,
  commit with -F, read the message back (`git log -1 --format=%B`),
  then delete the file — before pushing.
- Stage NAMED files only (never `git add -A`) so a sibling session's
  uncommitted work cannot ride the commit — and after any bulk staging,
  verify the staged list against the expected path prefixes (the change
  itself, `git diff --name-only`, is the staging set for mechanical
  rewrites: two consecutive pushes once left riders behind because the
  sed batch touched six files and the hand-typed add list had four; an
  EMPTY `git status` is part of the push gate, not an afterthought).
  A `git rm` STAGES the deletion itself: leave deleted paths out of
  later `git add` lists — a staged deletion has no worktree file, and
  `git add` on it fails with a pathspec error.
- Language gate before commit (ADR-0033): re-read the staged diff —
  every written line is English. Cheap mechanical catch:
  `git diff --cached | rg 'ä|ö|ü|ß|Zweck|Regeln|Facette|Pflege|wird|nicht|muss'`.
  Hits are inspected, not silently kept; deliberately non-English test
  data is the named exemption. A sibling repo with its own landing
  dance (fabro-test: `just land <subject>`) needs the same look at its
  docs, not only at its scripts.
- BENCH-REPO LANDINGS GO THROUGH `land.nu`, NEVER a hand-rolled merge
  (retro sprint 107, K3): the dance carries two disciplines a manual
  `gh pr merge --admin` silently skips — it commits exactly its
  `--paths` list (foreign working-tree edits, a sibling's WIP or a
  stray lefthook.yml change, stay OUT of the landing) and it waits for
  every check to REPORT before merging (a red prestate is read, never
  merged blind). `nu scripts/land.nu '<subject>' --paths ['FACETS.md']`
  narrows the staging. When a hand-rolled landing is unavoidable, read
  `gh pr checks <n>` BEFORE the merge — `--admin` included: an unread
  red merged behind the admin flag is the finding class (2026-12-04,
  fabro-test PR #246).

## Shared-checkout and tracker-write traps

- A SHARED checkout means shared FILES: whole-file commits can sweep a
  sibling's tracker lines into your commit. Check the per-id diff for
  foreign ids before committing a shared file, land your own lines
  promptly, and re-read `iterate-state.json` before writing — the
  sibling session counts its closures into the same ledger.
- CONFIG TRAP (the GitButler era): a hand-edited INVALID
  `vcs_manager` value made sync wipe a config file to EMPTY; the repo
  now carries NO `vcs_manager` key (plain default). Valid keys when one
  is ever needed: project/version/max_plan_depth/vcs_manager.
- Shell-written tracker text NEVER carries backticks or `$(` through a
  `bash()` command line: bash executes them as command
  substitution — a close reason containing backticked phrases ran the
  command inside and created three empty files at the repo root. Write
  the payload to a file and pass `--reason "$(cat /tmp/reason.txt)"`;
  after any shell-based tracker write, sweep `git status` for stray
  untracked entries and delete them before committing.
- ITEM BODY/TITLE EDITS GO THROUGH `fabro work update`, NEVER a direct
  forge edit (`gh issue edit`): GitHub is the storage, the facade's
  materialized view is the read surface (ADR-0032) — a forge-side edit
  leaves the store STALE (the `show` answer keeps serving the old body
  until someone runs `fabro work refresh --item <n>`, ADR-0050's
  foreign-edit door). The 2026-12-06 incident: a grill decision
  rewritten via `gh issue edit` read the OLD decision back through
  `fabro work show`; repaired by refresh + re-asserting the content
  through the facade. The work#1658 gap (no comment-write door) covers
  COMMENTS only — it does not license forge-side body/title edits, and
  a forge-side write is not "done" until the refresh ran.
- NEVER a file-WRITE and its file-CONSUME in one PARALLEL tool block
  (three times in one sprint: a cp backup raced its own edit and held the
  PRE-FIX; a close cat'd a file landing a second later and CLOSED THE
  ITEM WITH AN EMPTY reason — repaired by a comment, but the close
  comment is the evidence record). Sequence them: write, observe the
  result, then consume.
- NEVER amend a PUSHED commit: the branch refuses force-push and
  local/remote diverge. Check `git status` against the remote tip
  before any amend; recovery is `git reset --soft <pushed-sha>` + a
  fresh commit — correctable, but a wasted gate round.
- A create whose post-processing dies still created the record: capture
  exactly one id per intended create and `fabro rm --force` duplicates
  immediately — submitted ghosts count as active runs and wedge the
  push gate. The same class hits tracker creates: piping a create's
  JSON into a consumer that crashes still lands the record — write CLI
  json to a FILE, parse the file, and sweep the tracker diff for
  surprise new ids before committing.

## Push policy

- THE BRANCH DOOR COMES FIRST (ADR-0040, user rule 2026-11-13): session
  content changes never push `denkhaus` directly. Branch
  (`fix/…` / `feat/…` / `docs/…`) → push (branch pushes stay ungated) →
  PR against `denkhaus` with the `merge:enabled` label → the MERGER
  integrates it. Never self-merge, never wait locally for a free slot
  (no push-gate blocking, no claim/queue waiting): the branch door is
  always open and integration is asynchronous (precedents: PR #516 the
  first, PR #526 the AGENTS.md CLI section). After EVERY PR create,
  switch the checkout BACK to `denkhaus` immediately (user rule
  2026-11-13) — a feature branch left checked out breeds accidental
  commits on the wrong branch. The trunk push through
  `push-gate.nu` below is the EXCEPTION path — the sprint ledger and
  release commits that must ride the trunk itself.
- During the cycle: branch updates and read-only integration stay
  allowed; the PUSH direction is gated to one mechanical decision at
  the END: `nu .fabro/scripts/push-gate.nu` (exit 0 = open: no running
  pass AND no open run PR). Check and push share one cell; the gate
  runs UNPIPED; the push itself is `git push origin denkhaus`.
- The RC traps, all live incidents: `gate | tail -1 && git push` pushed
  straight through a REFUSED verdict while a loop pass ran (`&&` behind
  a pipe reads the pipe member's exit code); `cmd; echo RC=$?; if
  [ $? -eq 0 ]` reads ECHO's status, not cmd's — capture `rc=$?` on the
  line DIRECTLY after the gated command and branch on `$rc`. A repaired
  gate is validated against a known-active line state before its first
  OPEN verdict is trusted. Incident restore may push as soon as no pass
  runs — it does not wait for the cycle's end gate.

## Deploy windows

- THE PAUSE LEADS THE WINDOW (operator directive 2026-12-05): the moment
  a deploy is PLANNED — not when the apply is staged — pause ALL gears.
  Full-stop lead time is required: in-flight conductor passes and stray
  gear ticks race the apply (a container recreate mid-pass orphans the
  pass). A gear the window still needs fires MANUALLY (`fabro automations
  fire`, on_overlap-safe), never by leaving its schedule running. The arm
  phase re-enables the operator-decided set after the live proof.
- Deploy only while no conductor pass runs.
- PRE-DEPLOY BENCH GATE: before EVERY
  deploy window, refresh the local stack and run the fabro-test
  workbench — TWO repos: `just up` IN THE FABRO REPO (the full local
  pipeline: clean, build image, install CLI, run-images, compose up,
  wait-healthy, smoke; flock-locked; run-images requires the pushed
  line tip), then `cd ~/dev/fabro-test && just workbench` (the facet
  table: probes + platform checks + mini, ~15 min). A RED table means
  NO window: fix or file first (the repo's own rule — new product bugs
  land as FACETS row + probe BEFORE any deploy). The bench refuses a
  non-local FABRO_SERVER; carry the local override explicitly.
  COMPOSITIONAL GATE (user decision sprint 81, re-demanded 2026-11-12
  after two wasted full rounds): the gate COMPOSES — a full table is
  due once per stack/payload state; a red fixed by a targeted change
  is proven by its SINGLE-PROBE drive plus, for integration legs, a
  direct manual drive of the leg's script; the previous table remains
  valid evidence for every untouched facet. NEVER rerun the full bench
  to re-see greens you already have.
- GATE-TOUCHING DEPLOYS: before the window, run
  `just smoke-window-gate` (the twin-scenario smoke: scripted 429 ->
  tick holds + manual fire refused; reopen -> next recheck tick fires)
  — a gate fix that needs a deploy to find out is a 40-minute
  turnaround; the smoke answers it in seconds, locally.
- Pause the line first: automation replace with FULL body + `If-Match`
  revision + explicit `on_overlap: skip`; re-GET and verify it
  survived. Deploy nonblocking; smoke on the live host; re-enable;
  monitor via heartbeat.
- POST-DEPLOY PROOF CEREMONY (the fork.14 lesson): a deploy is
  only 'done & working' after ONE live proof of the shipped behavior —
  for gate/automation changes fire the automation once (between ticks,
  on_overlap-safe) and observe the run starting; never report success
  from version strings alone (the 17:30 Berlin tick once ran 13 min
  BEFORE the 17:43 apply and faked a 'fix does not work'). For a
  wire-observable behavior (a new field, a read door), the proof is
  `fabro api get <path> --server <host>` (work#1947): it seats the
  server and refreshes the token itself and prints the raw response —
  no curl, no auth.json archaeology, no stale-token trap.
- FAST DEPLOY RECIPE (same lesson): warm gopass BEFORE the build, edit
  the tofu pin DURING the build, skip CLI install + prune when
  unchanged — mechanical target <=30 min from commit to live proof.

## Toolchain and releases

- Tooling-repin rule: a fork release repin
  is COMMITTED locally and NEVER pushed on its own — the session owns
  every line push (behind the gate); repins riding their own push
  bypass the gate and move the tip past the deployed sha (the fork.5
  incident: parity refusal + stale release clone). Deploy-window ORDER:
  repin (if pending) -> version bump -> push -> clone-build -> tofu
  apply -> pin-toolchain — one window restores
  `line tip == deployed sha == pin target`.
- Fork releases follow ADR-0025 naming `<frozen-base>-fork.N` — the
  upstream `cargo dev release` path (origin main push) is WRONG for the
  line branch. Manual bump = workspace `Cargo.toml` version +
  `cargo update --workspace` + `just host-release <user@host> <port>
  <arch> <full-sha>` (tag `<version>-<sha>`); N increments once per
  built release; the base moves only with a deliberate intake
  decision. The local `image-release` recipe (build here + GHCR push)
  is RETIRED (removed 2026-11-10): the line builds host-side and the
  GHCR mirror pushes from the host.
- Toolchain pairing is RETIRED (ADR-0042): the toolchain environment is
  repo-declared and cooked by the engine at run initialization from the
  checkout itself — no registry tag, no pin step, no parity gate. (The
  retired `fabro env pin-toolchain --from-run-images` verb is gone from
  the CLI; the fork.37 window confirmed it 2026-11-15.)
- Recompute the sandbox-plugin sha per deploy (same pin rev usually
  means the same sha — verify, never assume):
  `docker run --rm --entrypoint sh <image> -c 'sha256sum
  /usr/local/bin/sandbox-driver-docker'`.

## Secrets

- Secret-gated steps (tofu/gopass) are probed with a BLOCKING
  `gopass show` WITHOUT a timeout wrapper BEFORE the step that needs
  them; the store relocks on its own TTL (~30 minutes — warming EARLY
  is not warming ENOUGH: probe again IMMEDIATELY BEFORE the apply, or
  the window stalls mid-ceremony asking the user twice, 2026-11-10).
  Ask the user to warm the store EARLY, not at deploy time. gopass
  cold cache hangs non-interactively.

## Production deploy

- The line's release path is HOST-BUILT (ADR-0041):
  `just host-release <user@host> <port> <arch> <full-sha>` builds and
  tags the image ON the release host (`denkhaus/fabro:<version>-<sha12>`;
  the full sha from `git rev-parse HEAD` of the pushed tip). The HOST
  ARGUMENT CARRIES THE USER (`root@<ip>`) — a bare IP makes scp connect
  as the local username and die on `/opt/fabro-release` permissions
  (2026-11-10). The tofu apply then CONSUMES THE LOCAL TAG
  (`fabro_image_ref=":<version>-<sha12>"` — nothing is pulled; a
  missing tag fails the docker_image read), so the recipe runs FIRST,
  the apply second.
- `just image-release` (build on THIS machine + GHCR push) is RETIRED
  (recipe removed 2026-11-10, user decision): it burned the local
  uplink and served no consumer — the GHCR repository is the
  FROM-SCRATCH FALLBACK, fed by the post-deploy host-side mirror push
  (`ghcr_mirror_enabled`, disabled while #1231 blocks the org-package
  write). The tofu `release_install`/`buildx_install` resources
  PROVISION the host for the recipe (git, the scp target, the buildx
  plugin); they do not build anything themselves — the build is the
  recipe's.
- After substantial engine changes (binary-need check: any `lib/` path
  in the merged work): build (above) + fabro-tofu apply — the window is
  DRIVEN BY `just deploy …` (scripts/deploy-window.nu): pause → build →
  pins → plan → [review the add/change/destroy shape] → apply → arm →
  commit. The gopass path for the state passphrase is deployment-
  private: it resolves at runtime from the tofu repo's
  `envs/state-secret` (kept out of every public artifact, user
  directive 2026-11-15).
- After EVERY tofu deploy: commit the fabro-tofu `variables.tf` image
  pin in the same session (the night-deploy near-miss: a night deploy applied
  via `-var` override, the uncommitted default bump was lost, and the
  next plain `tofu apply` would have rolled production back). The
  committed default must name the LIVE image before the session ends.

## Bench tooling (fabro-test)

- Script changes land through the one-command PR dance
  (`just land <subject>`), NEVER a manual reset dance; scripts with a
  deterministic-reset step refuse dirty trees.
- The bench (`nu scripts/workbench.nu`, local stack default) is the
  engine gate — a full table with only tracked known-reds (YELLOW,
  exit 0) is the pass state; every fresh red is a finding. Nu scripting
  pitfalls: `mulch prime nu` and `mulch prime tooling`.
