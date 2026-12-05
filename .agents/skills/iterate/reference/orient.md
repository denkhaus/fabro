# Orientation protocols (Phase 0)

Load at Phase 0. The one-world invariants, the sibling/roster protocol,
the PR sweep, the ledger and its review-gate arithmetic, rootprint, and
the friction score — with the incidents behind each rule. The evidence
index (`incidents.md`) carries the full stories.

## One world

- Everything works on the LINE branch `denkhaus` in the main checkout.
  Runs execute on the PRODUCTION server `https://mirtuell.net` — every
  line query carries `--server https://mirtuell.net`. The local server
  (127.0.0.1:32276) is for TESTS only. git worktrees never.
- `git pull --ff-only origin denkhaus` BEFORE reading tracker state when
  another machine may have run the line — the tracker view is
  branch-local.
- A HANDOFF'S STATE SECTION IS A CLAIM, NEVER EVIDENCE: handoffs are
  transport (ADR-0036) and their state goes stale between writing and
  reading — the sprint-90→91 handoff said "all 5 gears paused" while
  the merger was already enabled and integrating PRs. Re-probe gear
  state, PR state, and line state LIVE before acting on a handoff's
  state claims; its task list and history stay authoritative.
- Never checkout/reset the tree while a background cargo runs (the
  builder reads live sources; a mixed build invalidates the whole run).
  The same discipline binds SUBAGENT dispatches: two agents compiling
  in one tree at once invalidate both runs (sprint-90: the user stopped
  a subagent that kept compiling while a second instance worked the
  same checkout) — serialize dispatches that build, or give each
  building subagent its OWN worktree via worktrunk (`wt switch --create
  <branch> --no-cd`, operator directive 2026-11-17) so the trees are
  isolated by construction.
- SUBAGENT SESSIONS ARE NOT REVIVABLE (sprint-108): a subagent session
  is a child of its parent's session tree — when the parent dies, the
  recorded sessionID is unaddressable from any later session ("not a
  child of the current session"). The durable transport is the
  WORKTREE, never the conversation: dispatched subagents commit
  work-in-progress EARLY (small WIP commits), and a takeover session
  reads the uncommitted-or-WIP diff plus the tracker item body, then
  continues — it does not discard the predecessor's state and does not
  re-derive what the diff already carries.
- TAKEOVER DISPATCHES CHECK FOR ORPHAN ACTIVITY AT START (sprint-109):
  the dead parent's subagent sessions can survive as processes and keep
  editing the SAME worktree the takeover works in (sprint-109: the
  publish-retry orphan committed mid-flight; the files-fallback orphan
  worked 40 minutes in parallel). Every takeover dispatch prompt
  therefore carries: "at start, check the worktree for foreign
  activity (fresh mtimes, commits beyond the recorded base) and REPORT
  it — two writers in one tree invalidate each other's verification";
  and the dispatcher asks the operator to abort the orphan sessions
  (the operator stops them via the old parent — subagent tool calls
  with the orphan sessionID from a fresh session refuse).

## Sibling sessions (the roster protocol)

- Establish the sibling situation FIRST (a second
  /iterate alive in the same checkout found late). Another top-level
  session in this repo's cwd means a second /iterate is alive: the
  uncommitted pool, the tracker file and the ledger are then SHARED,
  and one line has one executor per surface.
- THE ROSTER COVERS EVERY REPO OF THE LINE (sprint 95, 2026-11-21):
  sibling agents live on fabro-test and fabro-tofu too — the
  architecture agent's PR series on fabro-test was invisible to a
  fabro-only roster check, and a land dance swept its WIP mid-series.
  The orient sweep greps the sibling PR lists per repo (gh pr list per
  repo, seconds); any repo with an active agent series is HANDS-OFF
  for this session's land dances until coordinated.
- On a sibling: pick a DISJOINT surface (code side vs loop assets),
  claim it in the tracker (a sibling's message queue can be full — a
  message then refuses; claim before messaging). Never commit the
  sibling's files: foreign uncommitted files in `git status` are the
  sibling's work, not an interrupted cycle of this session.
- NEVER `git stash` in the shared checkout: the
  stash stack is GLOBAL across concurrent sessions — a `-u` stash grabs
  every session's WIP and a pop restores someone else's, swapping the
  dirty-set in one second and misattributing ownership. Tree-state
  probes run read-only; suspending or restoring foreign WIP is never
  this session's operation.
- A checkout still showing `gitbutler/workspace` under
  `git rev-parse --abbrev-ref HEAD` is a machine that has not torn down
  the GitButler experiment — run the teardown ceremony FIRST, then read
  state (both machines tore the experiment down; see `incidents.md`).

## Open-PR sweep

- `gh pr list --repo denkhaus/fabro --state open` plus
  `gh pr checks <n>` for each — EVERY gh call carries
  `--repo denkhaus/fabro` explicitly: gh's DEFAULT repo in this checkout
  resolves to fabro-sh/fabro (verified), a different repo
  with colliding PR numbers; a bare `gh pr merge 427` there hit an
  unrelated old merge (no damage, but the checks/greens read first
  were the WRONG PR's).
- A run PR (`fabro/run/*` branches) with a RED dogfood-gate blocks
  auto-merge, fakes in-flight state, and wedges the push gate — repair
  BEFORE selecting: snapshot drift -> accept the snapshot ON THE RUN
  BRANCH and push (auto-merge then lands it); deeper breakage ->
  salvage-or-close decision.
- A run PR with ZERO reported checks is its own state — not green, not
  red (work PR #587 sat check-less for hours and the queue walk could
  not see it). Flag it in the sweep: the gate may never have triggered,
  and "no checks" is invisible to the red-gate rule above.
- A PR merged on another machine means the local view is stale: pull
  again. Green-but-waiting PRs: note them, do not touch.

## Line state

- `fabro ps` (mirtuell): a running pass plus an empty ready queue is
  fine (fail-closed park); a PARKED pass with a non-empty queue, a
  PARALLEL pass, or a lost `on_overlap:skip` is an incident. While the
  workflow works the tracker, this session claims nothing — one line,
  one executor. The reads are BOUNDED: the plain run list pages; the
  all-runs form prints hundreds of rows on production and goes to a
  file and a filter, never into the context.

## Sprint ledger and the review gates

- The ledger is `iterate-state.json` at the repo ROOT, session-LOCAL: the LINE
  implements none of the sprint mechanics (no ledger writes in lane
  assets, no reflection parks, no counters — fabro-cadd rejected, PRs
  #359/#360 closed not-planned).
- Reflection invariant: if `sprints_reflected < sprints_completed`, the
  pending reflection runs FIRST (Phase 6 short form) — no new sprint
  starts unreflected. The short form carries the same retro mandate as
  the full close: the reflection runs through the `@retro` skill and
  its candidates are jointly decided with the user (Phase 6 item 2).
  SESSION BOUNDARY (user directive 2026-11-20): this invariant binds
  the sprint's OWN session only. In a LATER session a missed retro is
  never run — record the waiver on the sprint's ledger note, set
  `sprints_reflected := sprints_completed`, and move on; the retro
  obligation binds the sprint session itself (close the sprint with
  its retro, not after).
- Three review gates ride the same cadence shape, each with a marker in
  `iterate-state.json` beside the notes; `null` means never run:
  - CODE-REVIEW (`last_code_review_at_sprint`): due when
    `sprints_completed % 2 == 0` and the marker differs — run the
    code-review skill (two axes, parallel sub-agents, frozen diff,
    tracker specs) over the commits since the last code review.
    Fixpoint = the tip AT THE END of the sprint named in the marker —
    derive it with `git log`, never HEAD~N.
  - ARCHITECTURE (`last_arch_review_at_sprint`): due when
    `sprints_completed % 3 == 0` and the marker differs — fire the
    LOCAL improve-codebase-architecture agent. Only its STRONG recommendations become
    work items automatically, worked
    LOCALLY; Medium/Weak candidates land in the sprint note, not the
    tracker.
  - RUST-SECURITY (`last_rust_security_review_at_sprint`): due when
    `sprints_completed % 5 == 0` and the marker differs — run the
    rust-security skill over the workspace diff since its last run.
  - Setting a marker records only a PASS that actually ran — a deferred
    gate (with rationale) leaves the marker where it was.
- Tracker reads always carry an explicit `--limit` (the facade's list
  caps silently at 50; the retired seeds CLI behaved the same — the
  caution carries over). `work list` for candidates; `work show <id>`
  for ids.

## Rootprint

- Production logs are queried through the `rootprint` CLI, per the
  skill at `~/.prime/agent/skills/rootprint/SKILL.md` (command map:
  search, hist, fields, values, trace, health;
  `search -q 'severity_text:ERROR'` is a valid field query — the
  `level` field does not exist). Do NOT read
  `docker logs rootprint-vector`: that container's stdout carries only
  vector's own boot lines; events go to the opentelemetry sink.
- Session-side raw HTTP against the API (nu `http get` with a token
  from `~/.fabro/auth.json`) 401s with a STALE OAuth token: only the
  CLI refreshes it silently (sprint-86 lesson, twice). Prefer the CLI
  verbs for prod reads; when raw HTTP is unavoidable, run one cheap
  CLI call first (`fabro ps`) so the refreshed token lands in
  auth.json, then read it (2026-11-12).
- QUERY SYNTAX (learned the hard way, 2026-11-10): the `body` field has
  NO positions indexed — a phrase-quoted body query
  (`-q 'body:"some phrase"'`) fails with QUICKWIT_VALIDATION 400.
  Match body text as AND-joined bare terms instead:
  `-q 'service_name:fabro AND severity_text:WARN AND body:create'`.
  Field-value pairs combine with AND; only field queries carry quotes
  safely.
- SCOPE BY SERVICE: the index is shared. Production is
  `service_name:fabro`, the local stack `service_name:fabro-lokal`,
  unrelated services ride along (e.g. `brightctl`) — always carry the
  service filter, or discover names first with
  `rootprint values --fields service_name --since 1h`.
- FIRST PROBE `rootprint health` (backend alive; a 401 is a key/config
  problem to fix, not a query to retry) — but health does NOT exercise
  the search token path: a locked gopass store fails `search` loudly on
  stderr with an EMPTY stdout, which reads as "no hits" if only the row
  count is read (2026-11-17: a "0 ERRORs" verdict had to be retracted).
  Read exit code and stderr before counting; `rootprint auth status` is
  the safe probe. WARM THE STORE BEFORE THE FIRST QUERY when line-watch
  or run evaluation is expected: ask the user for a blocking `gopass
  show` of the token path at orient start, not after the first failure
  (2026-11-19: the second relapse cost a user roundtrip mid-supervision;
  the store's TTL is ~30 minutes, so warm it again before late windows). `hist` gives the volume shape (`--interval 30m`),
  `search` the rows; search output is JSONL — redirect to a FILE and
  post-process (python/jq), never parse in the head of a shell call.
  Give search a generous timeout (minutes, not seconds).
- `severity_text` values are unreliable for catch-alls — filter on body
  text for those. INFO is not ingested, so run timelines come from
  `fabro ps`/events.
- For EVERY run under evaluation: correlate the run's rootprint window
  with its journal painpoints and land findings in ONE work item
  carrying both halves.

## Friction score

- `nu .fabro/scripts/friction-score.nu` once per cycle. Verdicts:
  `normal` (<0.30), `grind` (0.30–0.60), `architecture-due` (>=0.60) —
  they gate Phase 4. A cycle ending in grind journals the components.

## Sprint counting and notes rotation (Phase 6 mechanics)

- A SPRINT is one batch of 2–3 work items (Phase 1 composition) and
  counts ONCE when it closes at least one item this session worked
  LOCALLY with a substantive diff — the batch's other closures ride the
  same sprint. Docs-only, row-only, and verify-only closures never
  increment. LINE closures (loop lane, delegated develop runs) NEVER
  count — the line is not inside a sprint. Historical note: the
  bootstrap-era count of 3 includes develop-lane closures under the
  superseded lane-blind rule; kept as history, not recounted.
- Notes live in the `sprints` array:
  records of `{"sprint": <n>, "notes": ["<text>", …]}` — ONE record per
  sprint, SEVERAL notes per sprint possible (corrections and gate
  passes ride alongside), further fields added per need.
- Rotation (the brightctl port retro): after appending the
  sprint note, run `just rotate-notes` when sprints > 10 — the state
  file keeps the newest 10 SPRINTS; older records move UNCHANGED, one
  record per line, into `iterate-state-archive.jsonl` (history stays
  git-diffable; both ends validated; dedup keys on the sprint number).
  Deterministic and idempotent; `just rotate-notes-dry` previews. The
  script (`scripts/rotate-sprint-notes.nu`) is SESSION-OWNED: never
  registered in qualitygate batteries, never called by lanes, absent
  from the reflection query — it changes the file, not the loop. 90
  notes once cost every session start the 50 KB read limit (134 KB
  file) — that is why rotation exists.
