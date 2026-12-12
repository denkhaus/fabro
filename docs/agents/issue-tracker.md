# Issue tracker: Fabro work items (the central tracker, ADR-0032)

Issues for this repo live as **work items** in project `fabro` on the
production server, backed by the private tracker repo `denkhaus/work`
(GitHub Issues is the storage; the facade is the only session path).
Driven by the `fabro work` CLI. `.seeds` is RETIRED: frozen at the
cutover, history archived byte-exact under
`denkhaus/work/archive/denkhaus-fabro/`.

## Vocabulary (the word "seed" is retired)

An old "seed" is now a **work item**. Say "file a work item", never
"create a seed" — no new item carries a seed identity; only the 974
migrated items keep a `seeds:fabro-xxxx` label as their legacy anchor
(and old references keep resolving through it).

- "Erstelle ein Work-Item zu X" → create WITHOUT a lane: the item lands
  in the human-triage backlog.
- "Erstelle es auf der develop-Lane" → create with `--lane develop`: the
  develop line's candidate pool.
- "Schließe fabro-xxxx" → the legacy id still names the item; `show` and
  `close` accept it directly.
- "Was liegt auf develop?" / "Zeig das Backlog" → `list --lane develop` /
  the unlaned open items.

## Conventions

- **Server**: always pass `--server https://mirtuell.net` explicitly —
  never rely on `FABRO_SERVER` (bench hygiene rule). The `work` verb
  ships with the fork.26 build; until that deploy, use a tree build
  (`cargo build -p fabro-cli`, then `./target/debug/fabro work …`).
- **Create**: `echo "$body" | fabro work --server … create --project fabro
  --title "…" --body-file - [--lane develop] [--type bug] [--priority 1]
  [--label topic]`. Bodies NEVER travel on a command line — `--body-file -`
  reads stdin. `--type`/`--priority` derive the `type:<t>`/`prio:pN` labels
  (never hand-spell them; a contradicting raw `--label` of the same family
  is refused). Title and body must be non-empty; the server stamps
  `project:fabro` itself.
- **Keys**: the item key `denkhaus/work#N` is the canonical handle (use
  it in commits, PR bodies, docs). A bare `N` composes against the
  project's trackerRepo; a legacy id `fabro-xxxx` resolves through the
  `seeds:` label seam (server side from fork.26).
- **Labels (the standard)**: `prio:p0..p4` (default p2) ·
  `type:task|bug|feature|epic` ·
  `lane:loop|develop|architect|conductor` (open items only) ·
  free-form topic labels (`revision`, `engine`, …). `seeds:fabro-xxxx`
  is LEGACY-ONLY — never apply it to a new item.
- **Lanes are the ownership switch** (replacing the old `assignee`
  field, which work items do not have): an open item with NO lane = the
  human-triage backlog; `lane:develop` = the develop line's candidate
  pool; `lane:loop` = the loop line. The user moves items between lanes
  or closes them — that is the veto. Agents file unlaned unless told
  otherwise; the line only works its own lane. Lane moves stay a USER
  operation with ONE narrow run exception (operator decision
  2026-12-12, denkhaus/work#2154): a run may move an item that is
  UNAMBIGUOUSLY misrouted — the item's own text or the repo's declared
  facts establish that its fix surface is outside this repository or
  the demand waits on a deploy/live observation — to the operator's
  unlaned `ops` queue (`fabro_work_relane`, audited on the item). A run
  never moves an item to any other lane, never moves a locked item, and
  never re-lanes on a judgment call; a general lane move remains the
  user's `fabro work lane`.
- **Lane admission is vetted, one item at a time** (user directive
  2026-10-29): an item joins a lane only after an individual relevance
  check against the CURRENT codebase passes — its cited path or
  mechanism still exists and no landed work covers the demand. Never
  bulk-assign the migration-era pool; the backlog relevance pass
  closes the dead items and keeps only the hand-checked ones.
- **Lanes hold tranches, not pools** (user directive 2026-10-29): at
  most five hand-picked items per lane, selected for the current
  situation under the vetted-admission rule; when a tranche is worked
  through, a new one is selected and assigned — the same selection
  discipline as the sprint batch. The backlog lives unlaned.
- **Read**: `list --project fabro [--lane develop] [--limit N]
  [--query text]` (list is open-only; `--query` is the road to closed
  items) · `show --project fabro <selector>` (head + body verbatim;
  `--json` for structure) · `claims --project fabro` (the live run
  ledger, read-only).
- **Close**: `close --project fabro <selector> --reason "<evidence>"` —
  `--reason` is required and becomes the close comment; that is where
  the evidence lives (run ids, PR, commit).
- **Release (claims)**: `release --project fabro <selector>
  [--reason "..."]` — frees every live claim the item holds back to the
  queue, each one named. The run end is claim-blind by design
  (HOLD-UNTIL-ADJUDICATION, denkhaus/work#1774): a terminal run keeps
  its claim until the adjudicator verdicts — the reconciler releases
  on a refused verdict AND on the failed family pre-verdict
  (denkhaus/work#1620: a terminal `failed`/`dead` run with no verdict
  never reaches the adjudicator, so the reconciler releases its claim
  with the "run failed pre-verdict" reason on its next pass) — or the
  close lands-or-releases — this verb is the
  operator's manual way out of a stale hold, and the door `lock` names
  when it refuses ("release it before locking").
- **Dependencies (native edges, work#1682)**: `fabro work --server …
  block --project fabro <selector> --on <blocker>` adds a Blocked-By
  edge; `unblock --project fabro <selector> --on <blocker>` lifts it.
  Enforcement is hard on CLAIM only (operator decision 2026-12-07):
  while a blocker is OPEN, the claim pool skips the item and the grant
  door refuses it (409 `claim_blocked_by_open`); the close door stays
  free — ADR-0038's closure radius already governs closure. A closed
  item is never granted either (denkhaus/work#2153): the item's state
  is re-read live at the tracker before every grant, the grant door
  refuses a closed item (409 `claim_item_closed`), and the reconciler
  releases a claim whose item the tracker closed. A closed
  blocker makes the edge inert. Cycle-closing and self edges are
  refused at creation; edge keys name the project's own tracker repo
  (cross-repo edges land with the stage-2 foreign-key resolver,
  ADR-0058). `show` renders both directions (`blocked-by`, `blocks`);
  `list --blocked` / `list --ready` filter the views (ready = open and
  unblocked). The historical `Blocked-By: <key, …>` body-trailer lines
  are LEGACY PROSE — the server's refresh door backfills them into
  native edges idempotently (one migration moment); `block` remains
  the manual door.
- **Upstream PRs** to `fabro-sh/fabro` are referenced from the item
  body; the item closes when the PR merges AND the fix landed on our
  branch. PRs themselves are not issues.
- **CLOSES WHEN stays authoritative** (work#1967): when an operator
  clarification supersedes a CLOSES WHEN line, EDIT that line itself in
  the item body (the `update` door) — never only append the
  clarification in a comment or another body section. A later reader
  must never have to reconcile two contradictory acceptance wordings
  by inference (the work#1344 "spinner" specimen: the narrowing lived
  only in a comment while the original CLOSES WHEN paragraph stayed
  untouched).

## The closure radius and the unlink escape hatch (ADR-0038, work#1434)

A claimed item's **closure radius** is the set of OPEN work items
linked to the observation records of its runs: item → runs (the whole
claim history) → their `observation.recorded` records → the linked
items. The close door refuses while the BLOCKING radius is open
(`409 close_radius_open`); `work radius --project fabro <selector>`
shows it.

- **Soft residuals (work#1434)**: a link riding a PAINPOINT-category
  observation is a painpoint disposition — an independent follow-up
  ask, never an obligation on the parent. Items linked ONLY through
  painpoint observations ride the radius read's `residual` list and
  the close response's `residualRadius` pointer note; they never
  block the close. Only links through non-painpoint records (a note,
  or an unresolvable record) block.
- **Empty the radius by hand (the escape hatch)**: when a landed fix's
  item stays open because the radius still names items that should not
  block (the work#1418 specimen: a landed residual and a hardening
  follow-up held it for hours), the unlink door is the two-minute fix —
  `fabro work --server … unlink --project fabro <selector> --run
  <run-id> --seq <n>` removes ONE link row (idempotent: an absent pair
  reports `removed: false`, never errors). Find the (run, seq) pairs
  with `work radius` (each residual names its item; the run ids ride
  the item's claims history via `work claims --project fabro`) or the
  run's observation feed, unlink the stale links, and the next closing
  pass closes the item on its own. Use `force: true` on the close only
  as the last resort — it overrides the whole blocking radius and the
  response lists what it rode over.

## When a skill says "publish to the issue tracker"

Create via the stdin form above with context, acceptance criteria, and
evidence links (run ids, PR urls) in the body.

## When a skill says "fetch the relevant ticket"

`fabro work --server … show --project fabro <key|number|fabro-xxxx>`;
find candidates with `list --project fabro --query <terms>`.

## Wayfinding operations

Native `dep` edges exist (work#1682): `block`/`unblock` own them, and
`list --ready` / `list --blocked` read them. Map = a `type:epic` item
holding Notes / Decisions-so-far / Fog in its body. Child ticket = an
item whose Blocked-By edge (or legacy `Blocked-By:` body line) names
the map; unblocked = every blocker closed (readable via `show` or
`list --ready`). Frontier = the map's open, unblocked children, first
by number. Resolve = append the answer to the item body (`update`
endpoint), `close`, then append the pointer to the map's
Decisions-so-far.
