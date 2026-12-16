#!/usr/bin/env nu
# One battery-runner surface (fabro-eae5, arch-gate sprint 24 C3): the
# loop-asset battery registry lives HERE and only here. Before this
# script the path lists sat as literals in scripts/qualitygate.nu
# (check-loop-assets) and the loop lane's tester gate
# (.fabro/workflows/loop/scripts/loop-gate.nu — retired with the loop
# workflow, ADR-0039 stage G); the only defense was prose telling a
# session to run batteries by hand.
#
# Both callers route through this file:
#   product gate:  nu .fabro/scripts/battery-runner.nu all
#                  (replaces check-loop-assets' inline tier)
#   manual probes: any scope name below, one surface for humans and
#                  scripts alike (the retired loop lane's tester gate
#                  shared this entry point before ADR-0039 stage G)
#
# Scope surface (target contract):
#   lint      — lint-nu (every repo nu script) + lint-justfile (recipe
#               bodies) + prompt-lint
#   batteries — the registered smokes and fixture batteries below
#   all       — lint then batteries
#
# Exit 0 = green; first red stops and exits 1 (qualitygate style).
# Paths are repo-root-relative: both callers run from the repo root.
#
# Battery-authoring notes (fabro-b124, from the fabro-7762 residual arm):
# nu interpolation footguns keep costing debug cycles when writing or
# extending battery scripts (5 cycles on schema-parity-fixtures.nu, run
# 01M550CAX):
#   - a literal '(' inside $"..." opens a SUBEXPRESSION — prose parens
#     must be escaped or built with string concatenation instead
#   - '\)' next to variables mis-lexes; avoid escapes in interpolations
#   - 'join |' mis-parses inside closures on this nu version — use
#     'str join'
#   - parenthesized '++' chains around pipelines fail to parse — build
#     intermediates in lets
# lint-nu's bare-paren-check gates every repo script; when it reds, the
# fix is rewriting the interpolation, not silencing the lint.

# Registered smokes: pure-logic regression scripts (no live server, no
# cargo). Discovery is explicit and minimal — name each battery; do NOT
# blanket-run every .fabro/scripts/*.nu (stage-journal.nu and
# friction-score.nu are tools, not batteries).
const SMOKES = [
    '.fabro/workflows/develop/scripts/evidence-smoke.nu'
    # Claim-gate path battery (fabro-4c81): RETIRED with fabro-786a —
    # claim-check.nu left the graphs when the loop folded the claim
    # contract into the preflight's packet validation (develop's shape);
    # the spec-paths extraction lives on in the shared lib + the
    # tester's seed-spec-paths tier.
    # Graph-contract pin (fabro-83df/fabro-92e2, incident 2026-09-19):
    # the develop graph must keep its deterministic-exit contract —
    # planner ungated, preflight report-only, guard exits intact.
    '.fabro/workflows/develop/scripts/graph-contract-smoke.nu'
    # Loop-lane graph-contract pin (fabro-70b5): RETIRED with the loop
    # workflow (ADR-0039 stage G — the cutover's workflow cull); the
    # lane classification machinery it pinned died with the graph.
    # Revisor graph-contract pin (fabro-2357): RETIRED with the revisor
    # workflow (ADR-0038 stage 4 — the run-end observation filing
    # replaced it); its three fixture batteries left with it.
    # tracker-guard pure decision logic (fabro-0da8): RETIRED with
    # fabro-786a — tracker-guard.nu left the graphs when the loop moved
    # its drained-queue exit into the planner's work_next routing
    # (develop's shape; the split-brain cost run 01M5KNGHH0Z a full
    # planner pass).
    # Salvage-sweep analysis battery (fabro-f312, user directive
    # 2026-09-30): the dump analysis is the sweep's decision core, so
    # the battery pins the five verdict-relevant shapes — failed with
    # real work, journal-only bookkeeping, the green-lie, a diff-less
    # run, and a clean green run — with no live server in reach.
    '.fabro/scripts/salvage-sweep-smoke.nu'
    # The toolchain image's fabro-fetch layer (work#1978, reworked by
    # work#2092): the four tag-resolution modes of
    # .fabro/Dockerfile.toolchain's RUN block, extracted verbatim and
    # driven against a stubbed curl — the tag pin skips the latest
    # call, the ahead-checkout FATALs loud, the matching checkout
    # fetches from the release-pin probe's pinned tag, the bare tag
    # resolves — plus the probe arms (the trim through API noise, the
    # new-tag digest move, the loud empty) and the ordered cache-key
    # wiring pin that makes a deploy bust the fetch layer by
    # construction.
    '.fabro/scripts/toolchain-cli-fetch-smoke.nu'
    # reporter fact logic (ADR-0039 stages C+G): Dockerfile detection,
    # demand tokens, visibility verdicts, fact heads, and the facts-only
    # run through the channel shim (no close, no filings — the closeout
    # authority retired at stage G).
    '.fabro/workflows/develop/scripts/reporter-smoke.nu'
    # adjudicator fast-path sweep (ADR-0039 stage D part 2,
    # denkhaus/work#1107): trivial marks split by pull request, packets
    # for painpoint/radius/parked runs, fact-head dedupe, workflow
    # filter, routing envelope — driven through the channel shim over
    # the shared smoke harness.
    '.fabro/workflows/adjudicator/scripts/fast-path-smoke.nu'
    # develop lane check (denkhaus/work#1144, the sprint-81 start
    # stage): an empty lane records the routed lane-drained marker and
    # ends PR-less without a model call, an open lane hands to the
    # planner, foreign lanes do not hold the line open.
    '.fabro/workflows/develop/scripts/lane-check-smoke.nu'
    # post-review TS-client regen (denkhaus/work#1758, demand 2): the
    # diff-scoped regen stage between the reviewer's Approved verdict
    # and the reporter — the pure verdict arms (no-spec zero-cost skip,
    # fresh, spec-only regen) plus the full-script run through the
    # channel shim (package-absent and generate-failure deferred-action
    # records, the green regen leaving its output for the checkpoint).
    '.fabro/workflows/develop/scripts/ts-client-regen-smoke.nu'
    # (The two watchdog smokes retired with denkhaus/work#1931: the
    # watchdog workflow retired into the engine-side automation health
    # facility — the stall arms are pinned by the fabro-automation
    # health suite, the split check's function with it.)
    # work shim per-facade flag guard (#1130, born from the sprint-78
    # --all incident): foreign flags refuse naming the pair, owned flags
    # parse, the log entry carries exactly the spec's LOGGED flags —
    # the ARMS table's three-way lockstep pinned end to end.
    '.fabro/scripts/work-shim-guard-smoke.nu'
    # The closing pass (ADR-0039 stage E): the verdict-flipped queue
    # read, the empty-radius landing, the open-radius wait, the closed
    # item's idempotent done, the entry's project — through the shim.
    '.fabro/workflows/adjudicator/scripts/closing-pass-smoke.nu'
    # The reconcile stage (work#1615): the sweep's truth record after
    # the agent pass — packet runs classify from the queue doors
    # (enabled/parked/refused), a pending packet names the hole and
    # routes the soft exit, one truth note per pass — through the shim.
    '.fabro/workflows/adjudicator/scripts/reconcile-smoke.nu'
    # The settle stage (work#1906): the LLM-free filter between the
    # agent pass's visits — verdict/parked-fork notes settle their
    # packets, the filtered record re-serves in the feed's order, the
    # drained and batch-end routes carry no re-serve, unqualified notes
    # settle nothing — through the shim. work#1953 adds the stale-park
    # sweep arms: the open-item park untouched, the closed-item park
    # refused with the run resolved (the records ride the triager,
    # work#2171 retired the no_filing triage arm and its grant), the
    # verdict door's settled answer as the benign settled-skip
    # (work#2171), the sweep-only lap, the lap dedupe, the item-less
    # park.
    '.fabro/workflows/adjudicator/scripts/settle-smoke.nu'
    # The dispose stage (work#2176, ADR-0061 decision 5): the
    # deterministic validator between the agent pass's recommendation
    # and the verdict write — the rule table's every arm (the
    # recommendation present and in grammar, criteria cited, the
    # verified tree-check/landed-note/merged-PR arms, the refused
    # named-evidence and no-PR-reasoning arms, the parked fork-note
    # arm, the enabled pull-request and landed-note arms), the pass
    # paths marking exactly once, the verdict door's settled answer as
    # the benign settled-skip, the hard door failure failing the stage
    # — through the shim.
    '.fabro/workflows/adjudicator/scripts/dispose-smoke.nu'
    # Lap-transport round-trip battery (denkhaus/work#2126, arch review
    # STRONG 2/3): every writer-to-reader round-trip of the shared
    # lap-transport module — the cross-lap note grammar's ONE home —
    # pinned without live doors: the verdict/park-resolved/packets
    # renderers byte-identical to the heads the prompts record, legacy
    # prose heads parsing unchanged, the already-landed trigger's
    # verbatim capture, the routed-fact registry, and the one-home
    # repo-shape arm (no consumer carries a private grammar copy).
    '.fabro/scripts/lap-transport-fixtures.nu'
    # The adjudicate prompt's contract pin (denkhaus/work#2022): the
    # pinned-facet re-contract rule — the merge verdict refuses to
    # enable a change that reds a pinned facet without the facet's
    # re-contract in the same merge — stays in the prompt's own
    # wording. Pure file assertions, the graph-contract-smoke pattern.
    '.fabro/workflows/adjudicator/scripts/adjudicate-contract-smoke.nu'
    # The merger fast path (ADR-0039 stage E): clean merge + enabled
    # mark through the door, the merge_conflict packet, the malformed
    # PR-less park, parked re-entry, workflow filter — through the shim.
    '.fabro/workflows/merger/scripts/fast-path-smoke.nu'
    # The merger's park-resolve stage (denkhaus/work#2329): every
    # resumable park drives the run-resolve door once and settles to its
    # recorded verdict, a conclusion-less park is named and left alone,
    # no archive or delete call, the parks-only and settled-lap routes —
    # through the shim.
    '.fabro/workflows/merger/scripts/resolve-parks-smoke.nu'
    # The triager sweep (ADR-0044, work#1775): the feed read PER
    # CATEGORY (painpoint + deferred), deferred-born packets carrying
    # their category, filed/note records excluded, fact-head dedupe,
    # the graph-contract routing labels, the per-category pass title —
    # through the shim.
    '.fabro/workflows/triager/scripts/sweep-smoke.nu'
    # The triager prompt's already_linked contract pin (denkhaus/work#2121,
    # loop-load family): the manage door's idempotent echo is taught as
    # TERMINAL in the triage prompt — the rule named, the door's decisive
    # marker quoted verbatim, ONE generation per echoed record, advance
    # without re-verify — plus the parity arm holding the prompt's marker
    # to the door's actual response string.
    '.fabro/workflows/triager/scripts/triage-contract-smoke.nu'
    # Filing-lane battery (denkhaus/work#2154): an out-of-repo or
    # deploy-conditioned follow-on files UNLANED with the `ops` label —
    # the route named in the triage prompt, PROJECT_FACTS, the shared
    # observations include and the label standard — plus the parity arm
    # holding the `lane` parameter to the create tool and door.
    '.fabro/workflows/triager/scripts/filing-lane-smoke.nu'
    # close-claim battery RETIRED 2026-10-26 (cutover stage 5,
    # denkhaus/work#988): close-claim-check guarded commit subjects
    # claiming a seeds close the file tracker never saw; the tracker is
    # now the work-item server (closes go through it or never exist) and
    # the claim ledger owns in-flight state — the check's question is
    # structurally answered.
    # prompt-lint marker battery (fabro-cb5c): the synthetic-fixture-id
    # marker must silence ONLY its own file — the check keeps teeth on
    # unmarked files and every other prompt-lint check stays live on a
    # marked one. Runs the real lint against temp roots.
    '.fabro/scripts/prompt-lint-fixtures.nu'
    # seed-id predicate battery (fabro-e3c7): pins both shapes of the
    # shared lib/seed_id.nu accept-set (short + family) and both failure
    # modes — prompt-lint REDS on an unresolvable family literal, and the
    # predicate mints no id from ordinary repo words ('fabro-workflow').
    '.fabro/scripts/seed-id-fixtures.nu'
    # landed-open sweep battery (work#1553): pins the acceptance
    # chain's pool-hygiene predicate — a closable-enabled queue entry
    # whose item fold reads closable_landed flags, waiting and
    # claimless entries do not, and the flag line names item + run.
    '.fabro/scripts/landed-open-fixtures.nu'
    # release-sha battery (fabro-06da): release tags must name the
    # PUSHABLE line tip — only the allow-listed files may derive a short
    # sha, the two release scripts must call the policy site, and the
    # scanner proves it has teeth on a planted fixture.
    '.fabro/scripts/release-sha-fixtures.nu'
    # Provider-window gate twin-smoke presence battery (fabro-2919): the
    # twin scenarios are a Rust pin that runs in every plain fabro-server
    # test round; this battery is the silent-deletion net for the pin
    # file, its scenario names, and the justfile
    # ceremony recipe (`just smoke-window-gate`) that names it pre-deploy.
    '.fabro/scripts/window-gate-smoke.nu'
    # judgment-shadow sync battery (fabro-d367, fabro-091b,
    # denkhaus/work#1858): the develop lane's host hook declares the ONE
    # source file and runs it by path (the closure is its transport); the
    # battery simulates the engine's sh -c transport in the worker and
    # the local shape — both on the fallback road, a CLI without the verb
    # — and pins that a CLI with the verb receives the call as flags.
    '.fabro/scripts/judgment-shadow-sync-smoke.nu'
    # Tool allow-list admission lint (work#1624, the #1303 class): every
    # agent node's prompt must name only fabro_* tools its x.fabro_tools
    # grant admits — a prompt naming an ungranted tool burns discovery
    # rounds on a denial the engine enforces at call time (work#1303: the
    # reviewer's prompt commanded fabro_blob and named fabro_work_show
    # while the grant list had dropped them). HARD findings exit 1 and red
    # this battery; grants-without-mentions print as advisories and stay
    # green (the grant may serve the engine's own bookkeeping).
    '.fabro/scripts/lint-tool-grants.nu'
    # Engine-coupling lint (ADR-0052, denkhaus/work#1716): engine code
    # must not name a fabro project workflow. The forbidden names are
    # derived from .fabro/workflows/* at run time; a hit is red unless
    # scripts/lint-engine-coupling-exceptions.txt lists it, and an
    # exception without a hit is red too, so the list only shrinks.
    'scripts/lint-engine-coupling.nu'
    # Workflow-grants lint (ADR-0052, denkhaus/work#1716): the project's
    # allow-list of every [run.grants] block under .fabro/workflows/, and
    # exactly one declaring workflow per verdict field.
    'scripts/lint-workflow-grants.nu'
    # Log-curation lint (denkhaus/work#2330): the rootprint shipper's
    # curated-INFO allow-list must name every target whose INFO line is
    # an operator-visible milestone — the worklist-empty schedule skip
    # idled for an hour with no shipped line before this gate existed.
    'scripts/lint-log-curation.nu'
]

# Registered checked-in fixture batteries (seed fabro-ac84): the gate
# must EXECUTE the fixture scripts, not just parse them.
const BATTERIES = [
    '.fabro/scripts/dup-run-check-fixtures.nu'
    # Tool-pin parity battery (fabro-1893's missing net): the seeds CLI
    # pin must agree between .mise.toml and Dockerfile.toolchain — a
    # drift means run sandboxes and dev hosts speak different CLI
    # dialects. RED names both versions.
    '.fabro/scripts/tool-pin-parity-fixtures.nu'
    # Build-headroom battery (denkhaus/work#2045): the run-sandbox root
    # overlay saturation guard — the develop env_guard prune arm
    # (below-threshold prune of re-creatable caches: incremental,
    # registry/src, large extensionless deps binaries, dry-run and
    # no-op shapes) plus the toolchain image's CARGO_INCREMENTAL=0
    # reserve pin.
    '.fabro/scripts/build-headroom-fixtures.nu'
    # Toolchain vendored-suite battery (denkhaus/work#2098): the
    # petri-attractor-steps suite's run-sandbox runnability wiring —
    # the sandbox-driver-host plugin built from the vendored snapshot
    # and installed to /usr/local/bin, ripgrep as a direct pinned
    # musl-static binary (mise shims cannot resolve inside
    # plugin-scrubbed command environments), and AGENTS.md naming the
    # invocation the wiring makes green.
    '.fabro/scripts/toolchain-vendored-suite-fixtures.nu'
    # planner-preflight anchor battery (fabro-83df report-only
    # end-to-end case included; 0.5s measured 2026-09-19)
    '.fabro/scripts/planner-preflight-anchor-fixtures.nu'
    # planner-preflight goal-vs-grant claim-check battery (work#263):
    # the pure key helpers (extraction, normalization, match, inspect
    # argv) plus the end-to-end contract - a goal naming a foreign item
    # key REDS the claim contract with the full refusal, a matching key
    # (bare or full form) passes with goal_check, a generic key-less
    # goal passes un-compared, the no-run-id path skips open.
    '.fabro/scripts/planner-preflight-claim-goal-fixtures.nu'
    # Revisor overflow-ledger + filing-dedupe batteries (fabro-552a,
    # ADR-0032 phase 3): RETIRED with the revisor workflow (ADR-0038
    # stage 4) — the freshness/dedupe discipline they pinned lives in
    # the server's observation-filing filer and its unit tests now.
    # run-scope fixtures (fabro-70b5 part D): the run-scope
    # classification RED both ways, both lanes, plus the git base
    # derivation — this tier proves the meta lane's diff boundary.
    '.fabro/scripts/run-scope-fixtures.nu'
    # lane-script commons battery (denkhaus/work#1108): the shared
    # work-channel and run-anchor modules — the pure pins (branch parse
    # with the per-consumer off-run default, the fixed-string grep mark,
    # the argv builders with the --project-after-subcommand lesson) and
    # the extraction pins (every consumer SOURCES the lib; no mirror
    # def regrows beside it). The red-first core of the #1108
    # extraction; transport arms stay with the closeout/evidence smokes.
    '.fabro/scripts/lane-commons-fixtures.nu'
    # rust-style-guide skill parity (fabro-6538): .fabro/skills/
    # rust-style-guide (canonical — run-facing, the reviewer
    # contract's source) and .agents/skills/rust-style-guide (the
    # local-session mirror) must stay byte-identical; the battery
    # hash-compares both trees (run-images.nu's sha256 pattern).
    '.fabro/scripts/skill-parity-fixtures.nu'
    # likec4 landscape validation (retro 2026-11-01): the .likec4/
    # target-landscape project must validate — a spec/model typo once
    # reached the user before any check ran. HOST-ONLY: loudly skips
    # where bunx or the gitignored node_modules are absent (run
    # sandboxes); the dev-host sweep is the net.
    '.fabro/scripts/likec4-fixtures.nu'
    # Dependency freeze pin (ADR-0027, 2026-10-09): the locked revs of the
    # GIT-pinned engine dependency repos must equal the recorded list — a dep bump
    # cannot ride in silently; it is a deliberate edit plus a reason.
    '.fabro/scripts/dep-pins-fixtures.nu'
    # Vendored fork provenance (fabro-eeee, ADR-0034): every vendored
    # tree must still be the snapshot recorded in
    # vendor/PINS.toml (content hash, tree sha), and every patched crate
    # must resolve from the tree instead of a git source again.
    'scripts/vendor-pins-fixtures.nu'
    # vendor recipe argv battery (denkhaus/work#1866): `just vendor export
    # <name> --dry-run` bound --dry-run into the message slot and pushed a
    # real fork commit. Runs the recipe against a recording shim and pins
    # the argv: flags as flags, the message verbatim (work#1522), the
    # positional and -m forms. No fork is touched.
    'scripts/vendor-recipe-fixtures.nu'
    # planner-output schema parity battery (fabro-899b, arch-gate sprint 42
    # The schema-parity battery (fabro-899b) retired with the loop
    # workflow (ADR-0039 stage G): it existed to pin the develop/loop
    # planner-output schema pair, and the loop schema is gone. The
    # develop schema's loop-gate ban entry stays as a harmless vacuous
    # ban until the next schema revision.
    # seed-spec path fixtures (fabro-8a60): the pure core of the
    # qualitygate seed-spec tier — spec-named loop-asset path
    # extraction (globs/prefixes/URLs excluded), the missing-path RED
    # set, in-progress seed resolution — plus end-to-end RED/GREEN/
    # fail-open arms of the subcommand over a scratch git fixture and
    # a PATH-planted canned seeds CLI. The empty-edit pass must RED in
    # seconds, not a review cycle.
    '.fabro/scripts/seed-spec-paths-fixtures.nu'
    # verification-commons battery (denkhaus/work#1445, arch candidate
    # C1): the ONE diff-scope seam — run-id parse, run-base (checkpoint
    # hit + the work#1427 journal fallback + the head-parent last
    # resort), crate extraction, test-file/cfg(test) classification, web
    # predicate, and the nextest Summary parser with the
    # work#1424/#1432 FAIL-vs-unparseable verdict split. Pins the pure
    # shapes, the git-fixture base derivations, and the regrowth scan
    # over verify.nu/qualitygate.nu/run_anchor.nu (no mirror def or
    # regex literal regrows beside the module).
    'scripts/verification-commons-fixtures.nu'
    # condensed-output battery (denkhaus/work#1772): the quality gate's
    # --condensed mode pure core over canned cargo/nextest/rustfmt
    # shapes — compile/progress noise classes, the warning-block fold
    # (indented + bare line-number excerpt rows), the stream condenser
    # (error blocks ride, FAIL/Summary survive), the rustfmt diff-file
    # extraction — plus the plumbing pins (justfile arg passthrough,
    # the gate's --condensed flag and full-transcript tee surface).
    '.fabro/scripts/condensed-output-fixtures.nu'
    # Justfile lint fixture battery (denkhaus/work#1623): the justfile
    # cannot-start gate must have teeth — the make-style `$$` escape
    # and a shell syntax error RED, every just-only construct (inline
    # conditional interpolation, @-prefix, shebang recipe) stays green.
    'scripts/lint-justfile-fixtures.nu'
    # Warm-pool fossil-transplant battery (work#1885): the pool shares
    # ARTIFACTS, never build truth — a seeded build-script unit whose
    # dep-info points into a foreign tree must NOT survive the warm,
    # while a dependency artifact does (the vacuous-skip guard).
    'scripts/warm-target-pool-fixture.nu'
    # API mock-sync battery (denkhaus/work#1773): the spec
    # required-field sibling-grep gate must have teeth — an added
    # required field missing from a sibling-anchored mock JSON builder
    # REDs (the run-01M8KS3S6FZHBY8E49ME7AXED0 incident shape), a
    # stale field after a removal REDs, the distinctive-sibling pick
    # ignores a bystander sharing only a common property, and the
    # git-mode base resolution is driven end to end over a scratch
    # repo.
    'scripts/api-mock-sync-fixtures.nu'
    # Safety-table invariant battery (denkhaus/work#2056): the line's
    # delete/reap/claim invariants as properties over SEEDED
    # BOARD-SHAPE FIXTURES — the compositions the per-unit fixtures
    # never built (resumed parks, quota windows, trunk-move checkout
    # windows, mixed boards). Carries the work#2055 regression proof
    # (the pre-fix evaluator reads the incident board deletable while
    # the invariant REDS) and presence pins holding the lane's Rust
    # teeth and wiring in place. Runs on every gate: this battery tier
    # (both qualitygate main paths) plus the verify.nu implementer
    # lane's unconditional arm.
    'scripts/safety-invariants-fixtures.nu'
]

def run-list [kind: string, paths: list<string>]: nothing -> bool {
    for path in $paths {
        let res = (do { ^nu $path } | complete)
        if $res.exit_code != 0 {
            print -e $"battery-runner: ($kind) FAILED: ($path)"
            print ($res.stdout | str trim -r -c "\n" | lines | last 20)
            print -e ($res.stderr | str trim -r -c "\n")
            return false
        }
    }
    true
}

def "main lint" []: nothing -> nothing {
    print '== battery-runner lint: lint-nu (every repo nu script) =='
    let lint = (do { ^nu scripts/lint-nu.nu } | complete)
    print $lint.stdout
    if ($lint.exit_code != 0) {
        print -e $lint.stderr
        exit 1
    }
    print '== battery-runner lint: lint-justfile (recipe bodies parse, no make-$$) =='
    let jlint = (do { ^nu scripts/lint-justfile.nu } | complete)
    print $jlint.stdout
    if ($jlint.exit_code != 0) {
        print -e $jlint.stderr
        exit 1
    }
    print '== battery-runner lint: prompt-lint (literal hygiene) =='
    let plint = (do { ^nu .fabro/scripts/prompt-lint.nu } | complete)
    print $plint.stdout
    if ($plint.exit_code != 0) {
        print -e $plint.stderr
        exit 1
    }
    print 'lint green'
}

def "main batteries" []: nothing -> nothing {
    print $"== battery-runner batteries: ($SMOKES | length) smoke\(s\) + ($BATTERIES | length) fixture batter\(y/ies\) =="
    if not (run-list 'smoke' $SMOKES) { exit 1 }
    if not (run-list 'fixture battery' $BATTERIES) { exit 1 }
    print 'batteries green'
}

def main [scope: string = "all"]: nothing -> nothing {
    if not ($scope in ["lint" "batteries" "all"]) {
        print -e $"battery-runner: unknown scope '($scope)' \(lint|batteries|all\)"
        exit 2
    }
    if ($scope in ["lint" "all"]) { main lint }
    if ($scope in ["batteries" "all"]) { main batteries }
    print 'BATTERY RUNNER GREEN'
}
