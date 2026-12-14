#!/usr/bin/env nu
# Smoke test for evidence.nu's PURE helpers (fabro-bfe1), reshaped for
# the METADATA stage (work#1624, ADR-0051): sanitize, diff-sort-key,
# is-loop-path, total, the section printers (stat map, mode changes,
# classification, anomaly list, worktree, integrity) — exercised over canned fixtures
# without git (helpers that shell out — numstat-rows, run-base,
# worktree-state, claimed-item — are out of scope here; their logic is
# covered by the channel-resolve arms at the bottom and manual
# invocation).
#
# ADR-0051 deletion contract: the capture machinery is DELETED from
# evidence.nu (the git-diff text walks, the inline budgets
# HARD_CAP/EMIT_BUDGET/CHURN_DIFF_LINE_CAP, the blob-ref inlining, the
# inline spec/checks sections, the truncation disclosures). The pins
# below ASSERT the absence: the source must not carry the deleted
# names, and no metadata record may render diff text — the reviewer
# pulls patches via fabro_run_diffs/fabro_blob instead.
#
# The `source` const resolves against THIS file's directory, so the
# script runs from any cwd (closeout-smoke pattern):
#   nu .fabro/workflows/develop/scripts/evidence-smoke.nu

const EVIDENCE = "evidence.nu"
const SCRIPTS_DIR = (path self | path dirname)
# The harness's drive (the residual-boilerplate extraction, #1131):
# evidence keeps its own local fail and negative arm (it predates the
# harness's fail gate), but the drive idiom is shared.
use ($SCRIPTS_DIR | path join '..' '..' '..' 'scripts' 'lib' 'smoke_harness.nu') [drive pin-argvs]
source $EVIDENCE

def fail [what: string]: nothing -> nothing {
    print -e $"evidence-smoke: FAIL — ($what)"
    exit 1
}

# ---------------------------------------------------------------------------
# ADR-0051 absence pins: the deleted capture machinery must not return.
# ---------------------------------------------------------------------------

let ev_src = (open --raw ($SCRIPTS_DIR | path join 'evidence.nu'))
# Code-only scan: nu comments are `#` lines; the header comment NAMES the
# deleted machinery as documentation (ADR-0051's deletion contract wants
# the audit trail), so the pins assert absence from CODE, not prose.
let ev_code = ($ev_src | lines | where {|l| not (($l | str trim) | str starts-with '#') } | str join "\n")
# The inline budgets and their friends (the capture-era size machinery).
for gone in ["HARD_CAP" "EMIT_BUDGET" "CHURN_DIFF_LINE_CAP" "hard cap hit"] {
    if ($ev_code | str contains $gone) {
        fail $"evidence.nu must not carry deleted inline budget machinery: ($gone) — ADR-0051 deletion contract, the reviewer pulls and the stage emits metadata only"
    }
}
# The git-diff text walks and their disclosures.
for gone in ["diff-walk" "capped-diff-walk" "cap-changed-lines" "walk-failure-note" "zero-hunk-note" "truncated:" "UNSEEN"] {
    if ($ev_code | str contains $gone) {
        fail $"evidence.nu must not carry deleted diff-capture machinery: ($gone) — ADR-0051 deletion contract, no diff text rides the metadata"
    }
}
# The blob-ref inlining and the inline spec/checks sections: blob refs
# pass through to the reviewer's pull doors untouched, and the proof of
# record is the check transcript, not an inlined capture section.
for gone in ["resolve-blobrefs" "blob://sha256" "spec-section" "checks-section" "checks-transcript-path"] {
    if ($ev_code | str contains $gone) {
        fail $"evidence.nu must not carry deleted inline-section machinery: ($gone) — ADR-0051 deletion contract, the reviewer pulls diffs and reads the item itself"
    }
}
# Sourced-scope assertion: the deleted commands are really gone (not
# merely renamed in a comment).
if (which resolve-blobrefs | is-not-empty) {
    fail "resolve-blobrefs must not exist in the sourced evidence.nu scope (ADR-0051)"
}
if (which diff-walk | is-not-empty) {
    fail "diff-walk must not exist in the sourced evidence.nu scope (ADR-0051)"
}
if (which cap-changed-lines | is-not-empty) {
    fail "cap-changed-lines must not exist in the sourced evidence.nu scope (ADR-0051)"
}

# ---------------------------------------------------------------------------
# kept pure helpers — the metadata shape
# ---------------------------------------------------------------------------

# sanitize: bare "/word" tokens get backticked (agent skill-reference
# crash guard); uppercase-led tokens and token-free text pass through.
if (sanitize "run in /tmp dir") != "run in `/tmp` dir" {
    fail $"sanitize single token: (sanitize 'run in /tmp dir')"
}
# Two passes catch consecutive tokens — the trailing space of match one
# is the leading space of match two.
if (sanitize "a /b /c d") != "a `/b` `/c` d" {
    fail $"sanitize consecutive tokens: (sanitize 'a /b /c d')"
}
if (sanitize "path /Workspace stays") != "path /Workspace stays" {
    fail $"sanitize uppercase token must pass: (sanitize 'path /Workspace stays')"
}
if (sanitize "no tokens here") != "no tokens here" {
    fail "sanitize token-free text must be unchanged"
}

# diff-sort-key: source files sort before docs (a:/z: prefixes) — the
# reviewer pulls the source patches first.
if (diff-sort-key "lib/main.rs") != "a:lib/main.rs" {
    let source_key = (diff-sort-key 'lib/main.rs')
    fail $"diff-sort-key source prefix: ($source_key)"
}
if (diff-sort-key "docs/x.md") != "z:docs/x.md" {
    let doc_key = (diff-sort-key 'docs/x.md')
    fail $"diff-sort-key doc prefix: ($doc_key)"
}
if ((diff-sort-key "lib/main.rs") > (diff-sort-key "docs/x.md")) {
    fail "diff-sort-key must order source before docs"
}

# is-loop-path: dev-loop machinery paths are loop paths; product code
# and untracked roots are not.
let loop_pos = [".fabro/x" ".seeds/issues.jsonl" "scripts/q.nu" ".mulch/y" "justfile" "AGENTS.md" "CLAUDE.md" ".gitignore"]
for p in $loop_pos {
    if not (is-loop-path $p) { fail $"is-loop-path positive: ($p)" }
}
let loop_neg = ["lib/main.rs" "apps/fabro-web/src/x.ts" "README.md" "justfile.md"]
for p in $loop_neg {
    if (is-loop-path $p) { fail $"is-loop-path negative: ($p)" }
}

# total over a canned numstat fixture (the shape numstat-rows returns):
# binary "-" counts as 0, empty input degrades to 0.
let fixture = [
    {add: "10" del: "2" path: "lib/a.rs"}
    {add: "-"  del: "5" path: "logo.png"}
    {add: "3"  del: "1" path: "docs/b.md"}
]
if (total $fixture "add") != 13 { fail $"total add, binary as 0: (total $fixture 'add')" }
if (total $fixture "del") != 8  { fail $"total del: (total $fixture 'del')" }
if (total [] "add") != 0 { fail "total empty must be 0" }

# ---------------------------------------------------------------------------
# the metadata section printers (work#1624, ADR-0051 shape)
# ---------------------------------------------------------------------------

# stat-map-section: the completeness checklist and pull list — seed
# rows first tagged `seed`, churn rows tagged `churn`, one
# +adds/-dels line per file; empty input renders the none note; the
# header carries the PULL contract (every listed file must be pulled
# and adjudicated).
let map_seed = [{add: "10" del: "2" path: "lib/a.rs"}]
let map_churn = [{add: "1" del: "1" path: "justfile"}]
let map = (stat-map-section $map_seed $map_churn)
if not ($map | str contains "stat map: every changed file since run base") {
    fail "stat-map-section must carry the contract header"
}
if not ($map | str contains "must be pulled and adjudicated") {
    fail "stat-map-section must carry the pull contract (work#1624, ADR-0051)"
}
if not ($map | str contains "seed  +10/-2 lib/a.rs") {
    fail $"stat-map-section seed line: ($map)"
}
if not ($map | str contains "churn +1/-1 justfile") {
    fail $"stat-map-section churn line: ($map)"
}
if not ($map | str starts-with "\n== stat map") {
    fail "stat-map-section must open with its own section head"
}
if not ((stat-map-section [] []) | str contains "(no changed files since run base)") {
    fail "stat-map-section empty input must render the none note"
}
# print-chunked (work#1669): the stat map prints ONE LINE PER WRITE —
# the EAGAIN class at large changed-file counts dies with the single
# big write — and the bytes stay EXACTLY `print`'s (a newline-terminated
# section string plus the one newline `print` appends): the output
# contract never moves. Probed through a child nu (print writes process
# stdout; a pipe in this process cannot capture it), the probe file
# under mktemp -d outside the worktree, removed after.
do {
    let probe_dir = (mktemp -d)
    let chunk_probe = ($probe_dir | path join 'chunk.nu')
    let print_probe = ($probe_dir | path join 'print.nu')
    let source_line = ("source " + ($SCRIPTS_DIR | path join 'evidence.nu'))
    ($source_line + "\n" + 'print-chunked "line1\nline2\n"' + "\n" + "exit 0" + "\n") | save -f $chunk_probe
    ('print "line1\nline2\n"' + "\n" + "exit 0" + "\n") | save -f $print_probe
    let chunked = (do { ^nu $chunk_probe } | complete)
    let printed = (do { ^nu $print_probe } | complete)
    if $chunked.exit_code != 0 {
        fail $"print-chunked probe failed: ($chunked.stderr)"
    }
    if $chunked.stdout != $printed.stdout {
        fail $"print-chunked must be byte-identical to print: ($chunked.stdout) vs ($printed.stdout)"
    }
    if $chunked.stdout != "line1\nline2\n\n" {
        fail $"print-chunked byte shape: ($chunked.stdout)"
    }
    rm -rf $probe_dir
}
# And the wiring: main prints the stat map through the chunked writer
# (source scan, the same code-only strip the absence pins use).
if not ($ev_code | str contains 'print-chunked $stat_map') {
    fail "main must print the stat map through print-chunked (work#1669)"
}
# work#2004: the per-file pull-door classification beside the stat map —
# a fixture row without a dirty field is [diff-covered] (pure-fixture
# compatibility), a dirty churn row is EXPLICITLY classified as dirty
# loop-asset churn with no checkpoint blob (the run 01M95TF4H6
# .mulch/mulch.config.yaml class: listed +1/-0, no blob from any pull
# door, reviewer reconciled from raw git status), and a dirty seed row
# names uncommitted work the doors cannot show. The header teaches the
# tag contract.
if not ($map | str contains "seed  +10/-2 lib/a.rs [diff-covered]") {
    fail $"work#2004: a covered seed line must be tagged: ($map)"
}
if not ($map | str contains "churn +1/-1 justfile [diff-covered]") {
    fail $"work#2004: a covered churn line must be tagged: ($map)"
}
if not ($map | str contains "work#2004") {
    fail "stat-map-section must teach the dirty-tag contract in its header (work#2004)"
}
let map_seed_dirty = [{add: "2" del: "0" path: "lib/b.rs" dirty: true}]
let map_churn_dirty = [{add: "1" del: "0" path: ".mulch/mulch.config.yaml" dirty: true}]
let map_dirty = (stat-map-section $map_seed_dirty $map_churn_dirty)
if not ($map_dirty | str contains "seed  +2/-0 lib/b.rs [dirty — no checkpoint blob]") {
    fail $"work#2004: a dirty seed line must name the pull gap: ($map_dirty)"
}
if not ($map_dirty | str contains "churn +1/-0 .mulch/mulch.config.yaml [dirty loop-asset churn — no checkpoint blob]") {
    fail $"work#2004: a dirty churn line must be explicitly classified loop-asset churn: ($map_dirty)"
}
# The pure helpers behind the tags: row-dirty defaults false (fixture
# compatibility), pull-tag's three arms.
if (row-dirty {add: "1" del: "0" path: "x.rs"}) { fail "work#2004: a row without a dirty field must classify covered" }
if not (row-dirty {add: "1" del: "0" path: "x.rs" dirty: true}) { fail "work#2004: a dirty row must classify dirty" }
if (pull-tag {add: "1" del: "0" path: "x.rs"} true) != "[diff-covered]" {
    fail "work#2004: pull-tag covered arm"
}
if (pull-tag {add: "1" del: "0" path: "x.rs" dirty: true} true) != "[dirty loop-asset churn — no checkpoint blob]" {
    fail "work#2004: pull-tag dirty churn arm"
}
if (pull-tag {add: "1" del: "0" path: "x.rs" dirty: true} false) != "[dirty — no checkpoint blob]" {
    fail "work#2004: pull-tag dirty seed arm"
}

# work#2128: the mode-change record — `git diff --summary` mode-change
# lines for executable loop-asset scripts whose mode flipped since the
# run base, right under the stat map. A mode reset (100755 -> 100644,
# the harness edit tool's known reset) is invisible in numstat AND in
# every blob patch, so this record is the only mechanical surface the
# regression can surface on. Pure-section pins like the other tiers;
# mode-change-rows itself shells out to git and stays covered by the
# e2e arm at the bottom.
let mode_rows = [{old: "100755" new: "100644" path: ".fabro/scripts/fabro-work-shim.nu"}]
let mode_sec = (mode-change-section $mode_rows)
if not ($mode_sec | str starts-with "\n== mode changes") {
    fail $"work#2128: mode-change-section must open with its own section head: ($mode_sec)"
}
if not ($mode_sec | str contains "mode changes: git diff --summary") {
    fail $"work#2128: the section head must name the summary contract: ($mode_sec)"
}
if not ($mode_sec | str contains ".fabro/scripts/fabro-work-shim.nu mode 100755 => 100644") {
    fail $"work#2128: a mode flip must render its summary line: ($mode_sec)"
}
if not ($mode_sec | str contains "work#2128") {
    fail "work#2128: the section head must teach the blob-patch gap"
}
if ($mode_sec | str contains "diff --git") {
    fail "work#2128: mode-change-section must render NO diff text (ADR-0051 — metadata only)"
}
if not ((mode-change-section []) | str contains "(no mode changes since run base)") {
    fail "work#2128: mode-change-section empty input must render the none note"
}

# integrity-section: the header names both bases mechanically and the
# counts line carries the seed/churn totals plus the worktree label.
let integ = (integrity-section "abc1234" "denkhaus/work#1: T" "abc1234 (run base)" $map_seed $map_churn "clean")
if not ($integ | str contains "evidence: base=abc1234 seed=denkhaus/work#1: T diff-base=abc1234 (run base)") {
    fail $"integrity-section must carry the header line: ($integ)"
}
if not ($integ | str contains "integrity: seed-work=1 files +10/-2 | loop-churn=1 files +1/-1 | dirty-files=0 (no checkpoint blob, work#2004) | worktree=clean") {
    fail $"integrity-section must carry the counts line: ($integ)"
}
# work#2004: the integrity counts name how many stat-map rows are dirty
# (listed-but-blobless) so the reviewer reconciles the class without
# raw git status.
let integ_dirty = (integrity-section "abc1234" "denkhaus/work#1: T" "abc1234 (run base)" $map_seed_dirty $map_churn_dirty "dirty: 1 entries")
if not ($integ_dirty | str contains "dirty-files=2 (no checkpoint blob, work#2004)") {
    fail $"work#2004: the counts line must count dirty rows across both classes: ($integ_dirty)"
}

# seed-work-files-section: the classification's review-scope list —
# source files before docs, one numstat line each, NO diff text.
let files_sec = (seed-work-files-section [
    {add: "1" del: "1" path: "docs/b.md"}
    {add: "10" del: "2" path: "lib/a.rs"}
])
if not ($files_sec | str contains "seed work: changed files (review scope — pull each file's patch)") {
    fail $"seed-work-files-section must carry the pull-scope header: ($files_sec)"
}
if not ($files_sec | str contains "lib/a.rs +10/-2 [diff-covered]") {
    fail $"work#2004: the seed-work list must tag the pull-door class: ($files_sec)"
}
let files_dirty = (seed-work-files-section [{add: "2" del: "0" path: "lib/b.rs" dirty: true}])
if not ($files_dirty | str contains "lib/b.rs +2/-0 [dirty — no checkpoint blob]") {
    fail $"work#2004: a dirty seed-work row must name the pull gap: ($files_dirty)"
}
let files_lines = ($files_sec | lines | where {|l| $l | str contains "+"})
if (($files_lines | get 0) | str contains "lib/a.rs") == false {
    fail $"seed-work-files-section must list source before docs: ($files_sec)"
}
if ($files_sec | str contains "diff --git") {
    fail "seed-work-files-section must render NO diff text (ADR-0051 — the reviewer pulls)"
}
if not ((seed-work-files-section []) | str contains "(none — no project source changed since run base)") {
    fail "seed-work-files-section empty input must render the none note"
}

# loop-churn-section: counts only, never seed work.
let churn_sec = (loop-churn-section [{add: "1" del: "1" path: "justfile"}])
if not ($churn_sec | str contains "loop churn (dev-loop machinery") {
    fail $"loop-churn-section must carry its header: ($churn_sec)"
}
if not ($churn_sec | str contains "justfile +1/-1 [diff-covered]") {
    fail $"work#2004: the loop-churn list must tag the pull-door class: ($churn_sec)"
}
let churn_dirty = (loop-churn-section [{add: "1" del: "0" path: ".mulch/mulch.config.yaml" dirty: true}])
if not ($churn_dirty | str contains ".mulch/mulch.config.yaml +1/-0 [dirty loop-asset churn — no checkpoint blob]") {
    fail $"work#2004: a dirty churn row must be explicitly classified: ($churn_dirty)"
}
if not ((loop-churn-section []) | str contains "(none)") {
    fail "loop-churn-section empty input must render the none note"
}

# anomaly-section: NUMSTAT ONLY (work#1624, ADR-0051) — the reviewer
# adjudicates every listed file by pulling its patch, never from
# capture text; empty churn renders the no-anomaly note.
let anom = (anomaly-section [{add: "3" del: "4" path: "scripts/x.nu"}])
if not ($anom | str contains "anomaly: changed files NOT named by the seed spec") {
    fail $"anomaly-section must carry its header: ($anom)"
}
if not ($anom | str contains "adjudicate EVERY listed file") {
    fail $"anomaly-section must carry the adjudication contract: ($anom)"
}
if not ($anom | str contains "scripts/x.nu +3/-4") {
    fail $"anomaly-section must list the numstat line: ($anom)"
}
if not ($anom | str contains "scripts/x.nu +3/-4 [diff-covered]") {
    fail $"work#2004: the anomaly list must tag the pull-door class: ($anom)"
}
let anom_dirty = (anomaly-section [{add: "1" del: "0" path: ".mulch/mulch.config.yaml" dirty: true}])
if not ($anom_dirty | str contains ".mulch/mulch.config.yaml +1/-0 [dirty loop-asset churn — no checkpoint blob]") {
    fail $"work#2004: a dirty anomaly row must be explicitly classified — adjudication cannot pull its patch: ($anom_dirty)"
}
if ($anom | str contains "diff --git") {
    fail "anomaly-section must render NO diff text (ADR-0051 — the reviewer pulls)"
}
if not ((anomaly-section []) | str contains "(no anomaly files against the run base — loop files changed before the base only)") {
    fail "anomaly-section empty input must render the no-anomaly note"
}

# worktree-section: untracked-file visibility, sanitized.
let wt_sec = (worktree-section ["?? /tmp dir/thing"])
if not ($wt_sec | str contains "working tree") {
    fail $"worktree-section must carry its header: ($wt_sec)"
}
if not ($wt_sec | str contains "NO checkpoint diff") {
    fail $"worktree-section must teach the untracked contract: ($wt_sec)"
}
if not ($wt_sec | str contains "?? `/tmp` dir/thing") {
    fail $"worktree-section must sanitize bare /word tokens: ($wt_sec)"
}
if not ((worktree-section []) | str contains "(clean)") {
    fail "worktree-section empty input must render clean"
}

# spec-named-paths / spec-token-names / spec-names-path (fabro-d76c):
# null/empty seed -> [] (fail-open, pre-d76c split); path-shaped tokens
# are extracted from the description (sentence punctuation stripped);
# glob tokens name their subtree; bare root files match as words.
if (spec-named-paths null) != [] { fail "spec-named-paths null seed must be []" }
if (spec-named-paths {description: ""}) != [] { fail "spec-named-paths empty description must be []" }
let d76c_seed = {description: "Part (a): edit .fabro/workflows/develop/prompts/implementer.md as the fix; also touch .fabro/workflows/** graphs and the justfile, see docs/internal/x.md. Not paths: fabro-70b5, run 01M2K8TECWAHRR79PQ63V2C0ZP, PR #109."}
let d76c_paths = (spec-named-paths $d76c_seed)
if ".fabro/workflows/develop/prompts/implementer.md" not-in $d76c_paths {
    fail $"spec-named-paths must extract the named prompt file: ($d76c_paths)"
}
if "justfile" not-in $d76c_paths { fail $"spec-named-paths must catch bare root justfile: ($d76c_paths)" }
if "docs/internal/x.md" not-in $d76c_paths { fail $"spec-named-paths must strip trailing sentence dot: ($d76c_paths)" }
# Glob token promotes its subtree, exact token matches exactly, a bare
# directory token never promotes children, unrelated paths stay out.
if not (spec-names-path $d76c_paths ".fabro/workflows/develop/prompts/implementer.md") {
    fail "spec-names-path exact token must match"
}
if not (spec-names-path $d76c_paths ".fabro/workflows/loop/scripts/loop-gate.nu") {
    fail "spec-names-path glob token (.fabro/workflows/**) must promote subtree"
}
if (spec-names-path [] "lib/main.rs") { fail "spec-names-path empty set must never match" }
if (spec-names-path [".fabro/workflows"] ".fabro/workflows/loop/scripts/x.nu") {
    fail "spec-names-path bare directory token must not promote children"
}
if (spec-names-path ["docs/a.md"] "docs/b.md") { fail "spec-names-path sibling must not match" }

# classify-rows (fabro-d76c, the original incident reproduced): a product
# run whose seed spec names a loop-path prompt file must classify that
# file as seed work, not anomaly churn; unnamed loop paths stay churn in
# product and flip to seed work in loop; product code stays seed work in
# product and churn (anomaly) in loop unless the spec names it.
let incident_rows = [
    {add: "3" del: "1" path: "lib/apps/fabro-cli/src/main.rs"}
    {add: "5" del: "2" path: ".fabro/workflows/develop/prompts/implementer.md"}
    {add: "1" del: "1" path: ".fabro/workflows/develop/workflow.fabro"}
]
# Incident seed body: names the prompt file ONLY (no glob) — workflow.fabro
# stays unnamed and must remain anomaly churn in the product lane.
let incident_seed = {description: "Part (a): edit .fabro/workflows/develop/prompts/implementer.md as the fix. Basis: run evidence review."}
let incident_spec = (spec-named-paths $incident_seed)
let prod = (classify-rows $incident_rows "product" $incident_spec)
let prod_seed = ($prod.seed | get path)
let prod_churn = ($prod.churn | get path)
if "lib/apps/fabro-cli/src/main.rs" not-in $prod_seed { fail $"product seed work must carry product code: ($prod_seed)" }
if ".fabro/workflows/develop/prompts/implementer.md" not-in $prod_seed {
    fail $"fabro-d76c: spec-named loop path must be seed work in product lane: ($prod_seed)"
}
if ".fabro/workflows/develop/prompts/implementer.md" in $prod_churn {
    fail $"fabro-d76c: spec-named loop path must NOT be anomaly churn: ($prod_churn)"
}
if ".fabro/workflows/develop/workflow.fabro" not-in $prod_churn {
    fail $"unnamed loop path must stay churn in product lane: ($prod_churn)"
}
let lp = (classify-rows $incident_rows "loop" [])
if ".fabro/workflows/develop/workflow.fabro" not-in ($lp.seed | get path) {
    fail $"loop lane: loop assets must be seed work even unnamed: ($lp.seed)"
}
if "lib/apps/fabro-cli/src/main.rs" not-in ($lp.churn | get path) {
    fail $"loop lane: unnamed product code must be anomaly churn: ($lp.churn)"
}
let lp_named = (classify-rows $incident_rows "loop" ["lib/apps/fabro-cli/src/main.rs"])
if "lib/apps/fabro-cli/src/main.rs" not-in ($lp_named.seed | get path) {
    fail $"loop lane: spec-named product path must be seed work: ($lp_named.seed)"
}

# ---------------------------------------------------------------------------
# the planner brief tier (denkhaus/work#1759): the classification reads
# the planner brief's named paths BEFORE churn tagging — a path the
# brief names for this item is classification INPUT, not churn
# ---------------------------------------------------------------------------

# brief-named-paths (the shared lib's product-lane extraction, one home
# with the loop lane's spec-named-loop-paths): the incident's spec path
# extracts from brief prose; a URL and a glob drop (fail-safe — a
# glob-naming brief degrades, never promotes wrongly).
let brief_tier = "4. OpenAPI-first: edit docs/public/api-reference/fabro-api.yaml, then cargo build -p fabro-api and bun run generate; see https://host.io/x.md and .fabro/**."
let brief_paths = (brief-named-paths $brief_tier)
if $brief_paths != ["docs/public/api-reference/fabro-api.yaml"] {
    fail $"brief-named-paths must extract exactly the spec path: ($brief_paths | to json -r)"
}

# The incident reproduced (run 01M8J7ARNM): a product run whose brief
# names the spec yaml must classify that hunk as seed work (the
# spec-first half of the item's own feature), while an UNRELATED loop
# yaml stays churn — the over-match guard.
let yaml_rows = [
    {add: "36" del: "0" path: "docs/public/api-reference/fabro-api.yaml"}
    {add: "3" del: "1" path: "lib/apps/fabro-server/src/server.rs"}
    {add: "2" del: "0" path: "docs/schemas/unrelated.yaml"}
]
let yaml_body = "Implement the API spec change: handler and conformance test per demand 4."
let yaml_brief = "Demand 4: OpenAPI-first — spec first, then cargo build -p fabro-api, handler, conformance test, bun run generate (edit docs/public/api-reference/fabro-api.yaml)."
let yaml_named = ((spec-named-paths {description: $yaml_body}) | append (brief-named-paths $yaml_brief))
let yaml_prod = (classify-rows $yaml_rows "product" $yaml_named)
if "docs/public/api-reference/fabro-api.yaml" not-in ($yaml_prod.seed | get path) {
    fail $"work#1759: the brief-named spec path must classify as seed work: ($yaml_prod.seed | get path | to json -r)"
}
if "docs/public/api-reference/fabro-api.yaml" in ($yaml_prod.churn | get path) {
    fail $"work#1759: the brief-named spec path must not be anomaly churn: ($yaml_prod.churn | get path | to json -r)"
}
if "docs/schemas/unrelated.yaml" not-in ($yaml_prod.churn | get path) {
    fail $"work#1759 guard: an unnamed loop yaml must stay anomaly churn: ($yaml_prod.churn | get path | to json -r)"
}
if "lib/apps/fabro-server/src/server.rs" not-in ($yaml_prod.seed | get path) {
    fail "work#1759: product source must stay seed work"
}

# Degradation arm: an empty brief (the stream read failed or the
# planner wrote none) classifies exactly like the pre-work#1759 stage —
# tracker-body paths only, the unnamed spec path stays churn. Fail-open
# by design: degradation, never a wrong promotion.
let degraded = (classify-rows $yaml_rows "product" (spec-named-paths {description: $yaml_body}))
if "docs/public/api-reference/fabro-api.yaml" not-in ($degraded.churn | get path) {
    fail "work#1759 degradation: without a brief the unnamed spec path must stay churn"
}

# brief-from-stream (the pure parse over `fabro events --json`
# JSON Lines): only visit.completed derived records carry a stage's
# context updates, the stream is chronological so the LAST non-empty
# brief wins (a re-plan's brief supersedes), and prose/malformed lines
# never match.
let stream_a = {run_id: "r", stream_seq: 1, kind: "petri", item: {subject: {node: {name: "env_guard"}}, derived: {event: "visit.completed", outcome: {context_updates: {command.output: "gate log"}}}}}
let stream_b = {run_id: "r", stream_seq: 2, kind: "petri", item: {subject: {node: {name: "planner"}}, derived: {event: "visit.completed", outcome: {context_updates: {current_seed_brief: "first brief naming docs/a.md"}}}}}
let stream_c = {run_id: "r", stream_seq: 5, kind: "petri", item: {subject: {node: {name: "planner"}}, derived: {event: "visit.completed", outcome: {context_updates: {current_seed_brief: "second brief naming docs/public/api-reference/fabro-api.yaml"}}}}}
let stream_text = (($stream_a | to json --raw) + "\n" + ($stream_b | to json --raw) + "\nnot json at all\ncurrent_seed_brief prose only, no record\n" + ($stream_c | to json --raw))
if (brief-from-stream $stream_text) != "second brief naming docs/public/api-reference/fabro-api.yaml" {
    fail $"brief-from-stream must take the LAST non-empty planner brief: (brief-from-stream $stream_text)"
}
if (brief-from-stream "") != "" {
    fail "brief-from-stream empty stream must yield no brief"
}
if (brief-from-stream "current_seed_brief prose only") != "" {
    fail "brief-from-stream prose line must never match"
}

# ---------------------------------------------------------------------------
# check-transcript.nu wrapper pins (the recording half — unchanged by
# work#1624: the transcript stays the run's recorded proof)
# ---------------------------------------------------------------------------

# Negative-path pin (the wrapper records the guarded command's OWN exit
# code): run check-transcript.nu as a subprocess with an isolated
# transcript dir (the FABRO_CHECK_TRANSCRIPT_DIR override exists for
# exactly this battery) against a command that exits 7 with stderr —
# the wrapper must exit 7 AND the transcript record must carry
# `-> exit 7` plus the command's stderr, never a later command's code.
# The nested shell matters here: an embedded `exit` must not kill the
# wrapper's own bash before the marker write. The POSIX form this arm
# once used (`sh -c 'echo boom >&2; exit 7'`) is the #1190 trap shape,
# refused at registration since the guard landed — `nu -c` carries the
# same inner-exit semantics through the wrapper's documented escape
# hatch (nu probes) without the double-parsed POSIX payload.
let tdir_pin = (mktemp -d)
let wrapped = (do {
    with-env { FABRO_CHECK_TRANSCRIPT_DIR: $tdir_pin } {
        ^nu $"($SCRIPTS_DIR)/check-transcript.nu" -- "nu -c \"print -e boom; exit 7\""
    }
} | complete)
if $wrapped.exit_code != 7 {
    fail $"negative-path pin: wrapper must pass through exit 7, got ($wrapped.exit_code)"
}
if not ($wrapped.stdout | str contains "-> exit 7") {
    fail $"negative-path pin: streamed record must show exit 7: ($wrapped.stdout)"
}
let pin_files = (ls $"($tdir_pin)/*.md")
let pin_rec = (open --raw ($pin_files | get name | first))
rm -rf $tdir_pin
if not ($pin_rec | str contains "-> exit 7") {
    fail $"negative-path pin: transcript must record exit 7: ($pin_rec)"
}
if not ($pin_rec | str contains "[stderr] boom") {
    fail $"negative-path pin: transcript must carry the command's stderr: ($pin_rec)"
}
if ($pin_rec | str contains "exit-fallback") {
    fail $"negative-path pin: marker capture must not degrade: ($pin_rec)"
}

# Fail-open fallback pin: a guarded command that KILLS the inner bash
# (SIGKILL never runs the marker write) — the wrapper must fail open,
# taking the code from `complete`. Nu encodes the signal as -9 in the
# record (`-> exit -9`); the wrapper's own `exit -9` wraps to a u8
# process code of 247 (256-9) as the parent observes it.
let tdir_fb = (mktemp -d)
let killed = (do {
    with-env { FABRO_CHECK_TRANSCRIPT_DIR: $tdir_fb } {
        ^nu $"($SCRIPTS_DIR)/check-transcript.nu" -- "kill -9 \$BASHPID"
    }
} | complete)
if $killed.exit_code != 247 {
    fail $"fallback pin: wrapper must fail open with the wrapped 247, got ($killed.exit_code)"
}
let fb_files = (ls $"($tdir_fb)/*.md")
let fb_rec = (open --raw ($fb_files | get name | first))
rm -rf $tdir_fb
if not ($fb_rec | str contains "[exit-fallback] marker unreadable — code from complete") {
    fail $"fallback pin: record must carry the fallback line: ($fb_rec)"
}
if not ($fb_rec | str contains "-> exit -9") {
    fail $"fallback pin: record must carry complete's signal code -9: ($fb_rec)"
}
if ($fb_rec | str contains "-> exit 0") {
    fail $"fallback pin: killed bash must never record a green code: ($fb_rec)"
}

# Quoting-death hint pin (nested-shell mangling): a guarded command with
# UNBALANCED quotes (what a nested `sh -c "..."` probe mangled by an
# outer shell layer looks like) makes bash die at parse with exit 2 and
# no marker — the wrapper must fail open, record exit 2, and append the
# `[quoting]` hint pointing at the canonical mktemp nu-probe escape.
let tdir_q = (mktemp -d)
let mangled = (do {
    with-env { FABRO_CHECK_TRANSCRIPT_DIR: $tdir_q } {
        ^nu $"($SCRIPTS_DIR)/check-transcript.nu" -- 'sh -c "echo never-runs; exit 4'
    }
} | complete)
if $mangled.exit_code != 2 {
    fail $"quoting pin: wrapper must pass through bash parse exit 2, got ($mangled.exit_code)"
}
let q_files = (ls $"($tdir_q)/*.md")
let q_rec = (open --raw ($q_files | get name | first))
rm -rf $tdir_q
if not ($q_rec | str contains "-> exit 2") {
    fail $"quoting pin: transcript must record exit 2: ($q_rec)"
}
if not ($q_rec | str contains "[quoting]") {
    fail $"quoting pin: record must carry the quoting hint: ($q_rec)"
}
if not ($q_rec | str contains "mktemp") {
    fail $"quoting pin: hint must name the mktemp nu-probe escape: ($q_rec)"
}

# Nested-shell metachar refusal pin (denkhaus/work#1190): run
# 01M6X3WCQ1's recorded diagnostic — a nested `sh -c` payload whose
# unquoted graphviz arrow the inner shell parsed as a redirect, leaking
# echo's output into the repo-root file `b` that rode the evidence
# commit as seed work. The wrapper refuses the shape at registration:
# exit 64 (EX_USAGE — the command never ran), the REFUSED message names
# the parse-once escapes, and NOTHING lands in the transcript.
let tdir_ref = (mktemp -d)
let refused = (do {
    with-env { FABRO_CHECK_TRANSCRIPT_DIR: $tdir_ref } {
        ^nu $"($SCRIPTS_DIR)/check-transcript.nu" -- 'sh -c "echo digraph G { a -> b } | ... __render-graph"'
    }
} | complete)
if $refused.exit_code != 64 {
    rm -rf $tdir_ref
    fail $"refusal pin: wrapper must refuse the nested-shell metachar trap with 64, got ($refused.exit_code)"
}
if not ($refused.stderr | str contains "REFUSED") {
    rm -rf $tdir_ref
    fail $"refusal pin: refusal must print the REFUSED escape guidance: ($refused.stderr)"
}
if not ($refused.stderr | str contains "Nothing was recorded") {
    rm -rf $tdir_ref
    fail $"refusal pin: refusal must say nothing was recorded: ($refused.stderr)"
}
if ((ls $tdir_ref | length) != 0) {
    rm -rf $tdir_ref
    fail "refusal pin: the refused command must not land in the transcript"
}
rm -rf $tdir_ref

# Re-run stamp pin (a first-attempt failure fixed and re-run must not
# leave two indistinguishable records): the SAME command recorded twice
# into one isolated transcript dir must stamp the second record
# `[re-run 2]` naming the latest record as the proof of record, while
# the first record stays un-stamped; distinct commands never stamp.
let tdir_rr = (mktemp -d)
let rr_first = (do {
    with-env { FABRO_CHECK_TRANSCRIPT_DIR: $tdir_rr } {
        ^nu $"($SCRIPTS_DIR)/check-transcript.nu" -- "sh -c 'exit 0'"
    }
} | complete)
let rr_again = (do {
    with-env { FABRO_CHECK_TRANSCRIPT_DIR: $tdir_rr } {
        ^nu $"($SCRIPTS_DIR)/check-transcript.nu" -- "sh -c 'exit 0'"
    }
} | complete)
let rr_other = (do {
    with-env { FABRO_CHECK_TRANSCRIPT_DIR: $tdir_rr } {
        ^nu $"($SCRIPTS_DIR)/check-transcript.nu" -- "sh -c 'exit 3'"
    }
} | complete)
rm -rf $tdir_rr
if $rr_first.exit_code != 0 or $rr_again.exit_code != 0 {
    fail $"re-run pin: wrapper must pass through exit 0, got first=($rr_first.exit_code) again=($rr_again.exit_code)"
}
if ($rr_first.stdout | str contains "[re-run") {
    fail $"re-run pin: first record must not carry a re-run stamp: ($rr_first.stdout)"
}
if not ($rr_again.stdout | str contains "[re-run 2]") {
    fail $"re-run pin: second record of the same command must be stamped re-run 2: ($rr_again.stdout)"
}
if not ($rr_again.stdout | str contains "proof of record") {
    fail $"re-run pin: stamp must name the latest record as the proof of record: ($rr_again.stdout)"
}
if ($rr_other.stdout | str contains "[re-run") {
    fail $"re-run pin: a distinct command must never be stamped: ($rr_other.stdout)"
}

# ---------------------------------------------------------------------------
# Direct work-item mode through the channel shim (denkhaus/work#990):
# the metadata stage's claim-integrity check is the pin — the CHANNEL
# resolves the item (show) and THIS run's live claim must name it
# (claims). A temp git repo shaped like a run plus a shim state file
# make every arm deterministic; nothing here may ever touch a real
# server. Positive AND negative arms, per the edited-script dry-run rule.
# ---------------------------------------------------------------------------
const RUN_ID = "01SMOKE0000000000000000000"
const SHIM = ($SCRIPTS_DIR | path join '..' '..' '..' 'scripts' 'fabro-work-shim.nu')
let orig_cwd = (pwd)
let erepo = (mktemp -d -t evidence-e2e.XXXXXX)
try {
    cd $erepo
    git init -q -b $"fabro/run/($RUN_ID)" .
    git config user.email smoke@localhost
    git config user.name closeout-smoke
    echo base | save -f base.txt
    # work#2128: an executable loop-asset script present at the INITIAL
    # commit (the run base is the checkpoint commit's parent, which
    # includes this) — the mode-flip arm at the bottom flips a real
    # tracked 100755 bit against the base.
    mkdir ($erepo | path join '.fabro' 'scripts')
    '#!/bin/sh' | save -f ($erepo | path join '.fabro' 'scripts' 'exec-shim.sh')
    ^chmod +x ($erepo | path join '.fabro' 'scripts' 'exec-shim.sh')
    git add base.txt .fabro/scripts/exec-shim.sh
    git commit -qm "initial"

    # (a) Positive: the run holds a live claim on the item -> the
    # metadata header names the CHANNEL-resolved key and title, and the
    # output carries NO diff text (ADR-0051: metadata only).
    let ok_state = ($erepo | path join 'ok-state.json')
    {items: [{itemKey: "denkhaus/work#1", title: "Channel resolved title", body: "Edit lib/a.rs", state: "open", labels: []}],
     claims: [{claimId: "c1", itemKey: "denkhaus/work#1", runId: $RUN_ID, lane: "", state: "granted"}],
     observations: [{runId: $RUN_ID, seq: 1, category: "deferred", text: "scope move"}],
     nextKey: 8001, log: []} | to json --raw | save -f $ok_state
    let ev_ok = (drive ($SCRIPTS_DIR | path join "evidence.nu") $ok_state [--work-item] '' '{"itemKey":"denkhaus/work#1"}')
    if $ev_ok.exit_code != 0 {
        fail $"evidence --work-item positive run failed: ($ev_ok.stderr | str substring 0..240)"
    }
    if not ($ev_ok.stdout | str contains "seed=denkhaus/work#1: Channel resolved title") {
        fail "evidence header must name the channel-resolved item key and title"
    }
    if not ($ev_ok.stdout | str contains "stat map: every changed file since run base") {
        fail "evidence output must carry the stat map record"
    }
    if ($ev_ok.stdout | str contains "diff --git") {
        fail "evidence output must carry NO diff text (work#1624, ADR-0051 — the reviewer pulls via fabro_run_diffs)"
    }
    # work#1759: the shim has no events arm, so the brief read fails —
    # the failure must degrade ADVISORY (a stderr notice, the stage still
    # green, the classification from the tracker body alone), never a
    # stage failure.
    if not ($ev_ok.stderr | str contains "brief read failed") {
        fail $"work#1759: the refused brief read must degrade advisory: ($ev_ok.stderr | str substring 0..200)"
    }

    # (a2) The no-op guard trips END TO END (work#1978 closes-when: the
    # guard trip provable): an empty diff (the erepo is clean at HEAD)
    # with NO deferred observation must red the stage BEFORE review —
    # the routing JSON with the stable failure reason on stdout, exit 1.
    # Under the pre-fix guard this arm stayed green: the work-wrapped
    # read failed and the fail-open convention skipped the guard.
    let noop_state = ($erepo | path join 'noop-state.json')
    {items: [{itemKey: "denkhaus/work#1", title: "T", body: "b", state: "open", labels: []}],
     claims: [{claimId: "c1", itemKey: "denkhaus/work#1", runId: $RUN_ID, lane: "", state: "granted"}],
     observations: [],
     nextKey: 8001, log: []} | to json --raw | save -f $noop_state
    let ev_noop = (drive ($SCRIPTS_DIR | path join "evidence.nu") $noop_state [--work-item] '' '{"itemKey":"denkhaus/work#1"}')
    if $ev_noop.exit_code == 0 {
        fail "work#1978: an empty diff with no deferred observation must red the stage through the no-op guard (the routing JSON, a non-zero exit)"
    }
    if not ($ev_noop.stdout | str contains "no_op_empty_diff") {
        fail $"work#1978: the red must carry the stable failure reason: ($ev_noop.stdout | str substring 0..240)"
    }

    # (b) Foreign claim: another run holds the item -> hard-fail.
    let foreign_state = ($erepo | path join 'foreign-state.json')
    {items: [{itemKey: "denkhaus/work#1", title: "T", body: "b", state: "open", labels: []}],
     claims: [{claimId: "c9", itemKey: "denkhaus/work#1", runId: "01FOREIGN00000000000000000", lane: "loop", state: "active"}],
     nextKey: 8001, log: []} | to json --raw | save -f $foreign_state
    let ev_foreign = (drive ($SCRIPTS_DIR | path join "evidence.nu") $foreign_state [--work-item] '' '{"itemKey":"denkhaus/work#1"}')
    if $ev_foreign.exit_code == 0 {
        fail "a run without a live claim on the item must hard-fail (the integrity check)"
    }
    if not ($ev_foreign.stderr | str contains "no live claim") {
        fail $"the foreign-claim refusal must name the missing claim: ($ev_foreign.stderr | str substring 0..160)"
    }

    # (c) Unresolvable item: the channel cannot show it -> hard-fail.
    let ghost_state = ($erepo | path join 'ghost-state.json')
    {items: [], claims: [{claimId: "c2", itemKey: "denkhaus/work#404", runId: $RUN_ID, lane: "", state: "granted"}], nextKey: 8001, log: []} | to json --raw | save -f $ghost_state
    let ev_ghost = (drive ($SCRIPTS_DIR | path join "evidence.nu") $ghost_state [--work-item] '' '{"itemKey":"denkhaus/work#404"}')
    if $ev_ghost.exit_code == 0 {
        fail "an unresolvable item must hard-fail (the channel is the resolver)"
    }

    # (d) Malformed packet -> hard-fail before ANY channel call.
    let bad_state = ($erepo | path join 'bad-state.json')
    {items: [], claims: [], nextKey: 8001, log: []} | to json --raw | save -f $bad_state
    let ev_bad = (drive ($SCRIPTS_DIR | path join "evidence.nu") $bad_state [--work-item] '' 'not-json')
    if $ev_bad.exit_code == 0 {
        fail "evidence --work-item must hard-fail on a malformed packet — a silent fallback would reintroduce the wrong-item capture class"
    }
    if not ($ev_bad.stderr | str contains "granted-item packet") {
        fail $"the malformed-packet refusal must name the packet: ($ev_bad.stderr | str substring 0..160)"
    }
    let bad_log = (open --raw $bad_state | from json).log
    if ($bad_log | length) != 0 {
        fail "a malformed packet must not reach the channel"
    }

    # (e) A missing FABRO_SERVER is refused loudly.
    let ev_noserver = (do {
        with-env {FABRO_BIN: $SHIM, FABRO_WORK_SHIM_STATE: $bad_state} {
            hide-env FABRO_SERVER
            echo '{"itemKey":"denkhaus/work#1"}' | nu ($SCRIPTS_DIR | path join "evidence.nu") --work-item
        }
    } | complete)
    if $ev_noserver.exit_code != 1 {
        fail "a missing FABRO_SERVER must be refused loudly (exit 1)"
    }

    # (a3) work#2004, the incident reproduced end to end: a tracked
    # loop-asset file modified but UNCOMMITTED (the .mulch auto-touch
    # class of run 01M95TF4H6 — listed +1/-0 in the stat map while NO
    # checkpoint blob carries it) must be EXPLICITLY classified in the
    # stored evidence, and a committed row must be tagged diff-covered —
    # the reviewer reconciles both from the metadata, never raw git
    # status. A checkpoint-marked commit anchors the run base first so
    # the committed/dirty split is real, then base.txt changes in a
    # plain commit (covered) and justfile takes an uncommitted line.
    echo j | save -f ($erepo | path join 'justfile')
    git -C $erepo add justfile
    git -C $erepo commit -qm $"fabro\(($RUN_ID)\): the fixture implementing checkpoint"
    echo two | save -f ($erepo | path join 'base.txt')
    git -C $erepo add base.txt
    git -C $erepo commit -qm "second"
    echo churn | save -a ($erepo | path join 'justfile')
    let dirty_state = ($erepo | path join 'dirty-state.json')
    {items: [{itemKey: "denkhaus/work#1", title: "T", body: "b", state: "open", labels: []}],
     claims: [{claimId: "c3", itemKey: "denkhaus/work#1", runId: $RUN_ID, lane: "", state: "granted"}],
     nextKey: 8001, log: []} | to json --raw | save -f $dirty_state
    let ev_dirty = (drive ($SCRIPTS_DIR | path join "evidence.nu") $dirty_state [--work-item] '' '{"itemKey":"denkhaus/work#1"}')
    if $ev_dirty.exit_code != 0 {
        fail $"work#2004: the dirty-classification run must stay green: ($ev_dirty.stderr | str substring 0..240)"
    }
    if not ($ev_dirty.stdout | str contains "churn +1/-0 justfile [dirty loop-asset churn — no checkpoint blob]") {
        fail $"work#2004: the uncommitted tracked loop path must be explicitly classified dirty: ($ev_dirty.stdout | lines | where {|l| $l | str contains 'justfile'} | str join ';')"
    }
    if not ($ev_dirty.stdout | str contains "seed  +1/-1 base.txt [diff-covered]") {
        fail $"work#2004: the committed seed row must be tagged diff-covered: ($ev_dirty.stdout | lines | where {|l| $l | str contains 'base.txt'} | str join ';')"
    }
    if not ($ev_dirty.stdout | str contains "dirty-files=1") {
        fail $"work#2004: the integrity header must count the dirty row: ($ev_dirty.stdout | str substring 0..200)"
    }
    if not ($ev_dirty.stdout | str contains "work#2004") {
        fail "work#2004: the stat-map header must teach the dirty-tag contract"
    }

    # (a4) work#2128, the incident reproduced end to end: an executable
    # loop-asset script whose mode the harness reset 100755 -> 100644
    # (work#1932's class) shows in the evidence capture through the
    # mode-change record — `git diff --summary` sees the worktree mode
    # flip against the run base even though the numstat shows no delta
    # for the path and no blob patch carries a mode line. The script
    # exists at the run base (initial commit) with the exec bit on.
    ^chmod -x ($erepo | path join '.fabro' 'scripts' 'exec-shim.sh')
    let ev_mode = (drive ($SCRIPTS_DIR | path join "evidence.nu") $dirty_state [--work-item] '' '{"itemKey":"denkhaus/work#1"}')
    if $ev_mode.exit_code != 0 {
        fail $"work#2128: the mode-flip run must stay green: ($ev_mode.stderr | str substring 0..240)"
    }
    if not ($ev_mode.stdout | str contains "== mode changes: git diff --summary") {
        fail $"work#2128: the mode-change record must ride the capture: ($ev_mode.stdout | lines | where {|l| $l | str contains 'mode'} | str join ';')"
    }
    if not ($ev_mode.stdout | str contains ".fabro/scripts/exec-shim.sh mode 100755 => 100644") {
        fail $"work#2128: the executable bit reset must render its summary mode line: ($ev_mode.stdout | lines | where {|l| $l | str contains 'mode change'} | str join ';')"
    }
    # The pre-flip run carried the none note — the record is present
    # and quiet when no mode changed (asserted on the earlier capture).
    if not ($ev_dirty.stdout | str contains "(no mode changes since run base)") {
        fail $"work#2128: a run without mode flips must render the none note: ($ev_dirty.stdout | lines | where {|l| $l | str contains 'mode change'} | str join ';')"
    }
} finally {
    # fail-exits bypass this (nu cannot catch exit); mktemp -t keeps any
    # leak in the system temp dir, never the worktree
    cd $orig_cwd
    rm -rf $erepo
}

# The no-op guard's decision table (retro sprint 108 K2): the silent-skip
# class — a green implementer outcome over an EMPTY diff (work#1459's lap
# 1: $12.82 + two hours before the reviewer surfaced it) — reds BEFORE
# review unless a deferred observation names the scope move. Pure-table
# pins: the IO wrapper (run_anchor + the work channel) stays covered by
# manual invocation, same split as numstat-rows.
if (no-op-verdict [{add: 5, del: 1, path: "x.rs"}] [] []) != 'pass' {
    fail 'non-empty seed rows must pass the no-op guard'
}
if (no-op-verdict [] [{add: 2, del: 0, path: "docs/x.md"}] []) != 'pass' {
    fail 'loop-churn rows must pass the no-op guard'
}
if (no-op-verdict [] [] [{category: deferred, text: "scope move"}]) != 'pass' {
    fail 'a deferred observation must pass the no-op guard on an empty diff'
}
if (no-op-verdict [] [] []) != 'red' {
    fail 'an empty diff without a deferral must red the no-op guard'
}
# The legitimate-empty-diff arm (denkhaus/work#1994): an empty diff
# beside a planner "Verification-only" or "Stale basis" label is the
# lap's NATURE — the claim needs no code change — not a lost-work
# signal, so the guard passes it instead of routing back through the
# no-op recovery loop (the treadmill that fired no_op_empty_diff twice
# per lap and took the soft exit). Any other label keeps the genuine
# no-op contract unchanged: red without a deferral, pass beside one.
const LEGITIMATE_LABELS = ['Verification-only' 'Stale basis']
for label in $LEGITIMATE_LABELS {
    if (no-op-verdict [] [] [] $label) != 'pass' {
        fail $"work#1994: an empty diff beside the planner label \"($label)\" is legitimate — the guard must pass it"
    }
    if (no-op-verdict [{add: 1, del: 0, path: "x.rs"}] [] [] $label) != 'pass' {
        fail $"work#1994: non-empty rows must keep passing beside the planner label \"($label)\""
    }
}
for label in ['' 'Seed claimed' 'Tracker empty' 'Already landed' 'Blocked' 'No-op' 'verification-only' 'Stale'] {
    if (no-op-verdict [] [] [] $label) != 'red' {
        fail $"work#1994: the genuine no-op contract must hold beside the planner label \"($label)\" — only the exact no-code-change labels legitimize an empty diff"
    }
    if (no-op-verdict [] [] [{category: deferred, text: "scope move"}] $label) != 'pass' {
        fail $"work#1994: a deferred observation must keep passing beside the planner label \"($label)\""
    }
}
# The label's source (work#1994): the planner's own routing directive
# on the run stream — the `output.preferred_label` of the LATEST
# visit.completed record whose subject is the planner node (a re-plan's
# label supersedes the earlier one, exactly like the brief). Every
# other stage, every other record kind, and every malformed line reads
# as no label — fail-closed: an unreadable stream keeps the genuine
# no-op guard fully armed.
def planner-visit [label: string, status: string = 'success']: nothing -> string {
    {kind: 'petri', item: {subject: {node: {name: 'planner'}}, derived: {event: 'visit.completed', outcome: {status: $status, output: {preferred_label: $label}}}}} | to json --raw
}
def foreign-visit [node: string, label: string]: nothing -> string {
    {kind: 'petri', item: {subject: {node: {name: $node}}, derived: {event: 'visit.completed', outcome: {output: {preferred_label: $label}}}}} | to json --raw
}
if (planner-label-from-stream (planner-visit 'Verification-only')) != 'Verification-only' {
    fail 'work#1994: the planner label must read off the planner visit.completed record'
}
let replan = ([ (planner-visit 'Verification-only') (foreign-visit 'reviewer' 'Approved') (planner-visit 'Seed claimed') ] | str join "\n")
if (planner-label-from-stream $replan) != 'Seed claimed' {
    fail 'work#1994: the LATEST planner visit wins — a re-plan supersedes the park label'
}
let foreign_only = ([ (foreign-visit 'reviewer' 'Stale basis') (foreign-visit 'implementer' 'Implemented') 'not-json-at-all' '' ] | str join "\n")
if (planner-label-from-stream $foreign_only) != '' {
    fail 'work#1994: non-planner stages and malformed lines must read as NO label — the stream is fail-closed'
}
if (planner-label-from-stream '') != '' {
    fail 'work#1994: an empty stream must read as NO label'
}

# ---------------------------------------------------------------------------
# The no-op guard's IO wrapper (work#1978): the observation read rides
# the OBSERVATION facade (facade-level --server, the registry's
# observation-list-argv), feature-detects the verb FIRST, and parses
# the CLI's {observations: [...]} envelope. Run 01M946Z8D2's guard was
# skipped on EVERY CLI version because its read went through the
# work-wrapped `call` shape — `fabro work --server X observation ...`
# is clap-rejected ("unrecognized subcommand 'observation'") regardless
# of the verb's presence, and the release-coupled sandbox CLI actually
# carries the verb. These arms drive the sourced no-op-guard against a
# capture-argv stand-in (the judgment-shadow legacy-CLI shape). The
# stand-in APPENDS every invocation to the capture file (probe, read,
# skip-painpoint record each land as their own block of lines), so the
# arms assert the whole call SEQUENCE, not just the last argv.
# ---------------------------------------------------------------------------
let guard_tmp = (mktemp -d -t evidence-guard.XXXXXX)
# The stand-in: APPENDS argv blocks to the capture file, then scripted
# responses — the minimal fake CLI the feature-detect + painpoint
# contract needs.
let standin_src = '#!/bin/sh
# work#1978 smoke stand-in: append argv, then scripted responses.
printf "%s\n" "$@" >> "$FABRO_GUARD_CAPTURE"
printf -- "---\n" >> "$FABRO_GUARD_CAPTURE"
if [ "${FABRO_GUARD_HELP_EXIT:-0}" != "0" ]; then
    exit 1
fi
case " $* " in
    *" --help "*) exit 0 ;;
esac
printf "%s" "${FABRO_GUARD_RESPONSE:-}"
exit 0
'
let standin = ($guard_tmp | path join 'fabro')
$standin_src | save -f $standin
^chmod +x $standin

# The capture's invocation BLOCKS: the stand-in separates argvs with a
# '---' marker line; one block = one CLI call's argv. Grouping walks
# the LINES explicitly — split row with a separator carrying a newline
# silently fails to match on file-pipeline input (index-of finds the
# marker, split row does not; the battery-authoring notes name the
# trap).
def capture-blocks [capture: string]: nothing -> list<any> {
    mut blocks = []
    mut cur = []
    for line in (open --raw $capture | lines) {
        if ($line | str trim) == '---' {
            if ($cur | is-not-empty) {
                let done = [$cur]
                $blocks = ($blocks ++ $done)
            }
            $cur = []
        } else {
            $cur = ($cur | append $line)
        }
    }
    if ($cur | is-not-empty) {
        let done = [$cur]
        $blocks = ($blocks ++ $done)
    }
    $blocks
}

# (a) The read argv must ride the observation facade: probe first
# (--help exit 0), then the registry shape — observation, facade-level
# --server, list, --run-id, --json; never the work wrapper, never
# --project (the read is run-scoped). The envelope parse must honor the
# deferred observation (the guard passes: it returns, no routing, and
# NO painpoint record fires on a pass).
let capture_a = ($guard_tmp | path join 'argv-a.txt')
with-env {
    FABRO_BIN: $standin
    FABRO_SERVER: 'http://127.0.0.1:1'
    FABRO_GUARD_CAPTURE: $capture_a
    FABRO_GUARD_RESPONSE: '{"observations": [{"category": "deferred", "text": "scope move"}]}'
} {
    no-op-guard [] []
}
let blocks_a = (capture-blocks $capture_a)
if ($blocks_a | length) != 2 {
    fail $"work#1978: a passing guard calls exactly probe + read, no record: ($blocks_a | length) invocations"
}
let read_argv = ($blocks_a | last)
if ($read_argv | is-empty) or (($read_argv | get 0) != 'observation') {
    fail $"work#1978: the guard's observation read must ride the observation facade, got: ($read_argv | str join ' ')"
}
if ($read_argv | any {|t| $t == 'work'}) {
    fail $"work#1978: the read must not wrap in the work facade \(call\): ($read_argv | str join ' ')"
}
if ($read_argv | any {|t| $t == '--project'}) {
    fail $"work#1978: the observation list read is run-scoped, no --project: ($read_argv | str join ' ')"
}
if ($read_argv | get 1) != '--server' {
    fail $"work#1978: --server seats at the FACADE level for observation: ($read_argv | str join ' ')"
}
for want in ['list' '--run-id' '--json'] {
    if ($want not-in $read_argv) {
        fail $"work#1978: the read must carry ($want): ($read_argv | str join ' ')"
    }
}

# (a2) The legitimate-empty-diff arm (work#1994): beside a planner
# no-code-change label the guard passes WITHOUT touching the CLI — no
# probe, no read, no painpoint record — and the stage stays green.
# The capture file must not even come into existence.
let capture_a2 = ($guard_tmp | path join 'argv-a2.txt')
with-env {
    FABRO_BIN: $standin
    FABRO_SERVER: 'http://127.0.0.1:1'
    FABRO_GUARD_CAPTURE: $capture_a2
    FABRO_GUARD_HELP_EXIT: '1'
} {
    no-op-guard [] [] --planner-label 'Verification-only'
    no-op-guard [] [] --planner-label 'Stale basis'
}
if ($capture_a2 | path exists) {
    fail "work#1994: a legitimate empty diff must pass the guard with NO CLI call — the stand-in was invoked"
}
# ... and the arm is inert beside every other label: the stand-in
# stays a verb-less CLI here, so the genuine no-op path takes the loud
# feature-detect skip (work#1978) — the label did not short-circuit it.
let capture_a3 = ($guard_tmp | path join 'argv-a3.txt')
with-env {
    FABRO_BIN: $standin
    FABRO_SERVER: 'http://127.0.0.1:1'
    FABRO_GUARD_CAPTURE: $capture_a3
    FABRO_GUARD_HELP_EXIT: '1'
} {
    no-op-guard [] [] --planner-label 'Seed claimed'
}
if not ($capture_a3 | path exists) {
    fail 'work#1994: an empty diff beside a lap label must keep arming the genuine no-op guard (the CLI probe must run)'
}

# (b) The feature-detect: a verb-less CLI (the judgment-shadow legacy
# shape) must be probed FIRST — the read never fires, and the loud skip
# must ALSO land a queryable painpoint record on the observation
# channel (work#1978 review fold: a skip nobody could query is the
# archaeology class; stderr keeps printing beside the record). The
# record is advisory: the stand-in answers it, the guard still returns.
let capture_b = ($guard_tmp | path join 'argv-b.txt')
with-env {
    FABRO_BIN: $standin
    FABRO_SERVER: 'http://127.0.0.1:1'
    FABRO_GUARD_CAPTURE: $capture_b
    FABRO_GUARD_HELP_EXIT: '1'
} {
    no-op-guard [] []
}
let blocks_b = (capture-blocks $capture_b)
if ($blocks_b | is-empty) {
    fail 'work#1978: the guard must feature-detect the verb before reading (no probe ran)'
}
if (($blocks_b | get 0 | length) != 2) or (($blocks_b | get 0 | get 1) != '--help') {
    fail $"work#1978: a verb-less CLI must see the --help probe FIRST: ($blocks_b | str join ' | ')"
}
if (($blocks_b | any {|blk| '--run-id' in $blk })) {
    fail $"work#1978: the read must never fire on a verb-less CLI: ($blocks_b | str join ' | ')"
}
let rec_blk = ($blocks_b | where {|blk| '--category' in $blk })
if ($rec_blk | is-empty) {
    fail $"work#1978: the loud skip must record a painpoint on the observation channel: ($blocks_b | str join ' | ')"
}
if ($rec_blk | get 0 | any {|t| $t == 'painpoint' }) {
    # the category value rides argv verbatim
} else {
    fail $"work#1978: the skip record must carry category painpoint: ($rec_blk | str join ' | ')"
}

# (c) The unparsable branch: help passes, the read answers garbage —
# the guard takes the loud unparsable skip AND records its painpoint.
let capture_c = ($guard_tmp | path join 'argv-c.txt')
with-env {
    FABRO_BIN: $standin
    FABRO_SERVER: 'http://127.0.0.1:1'
    FABRO_GUARD_CAPTURE: $capture_c
    FABRO_GUARD_RESPONSE: 'not-json-at-all'
} {
    no-op-guard [] []
}
let blocks_c = (capture-blocks $capture_c)
if (($blocks_c | where {|blk| '--run-id' in $blk } | is-empty)) {
    fail $"work#1978: the unparsable arm must have fired the read: ($blocks_c | str join ' | ')"
}
if (($blocks_c | where {|blk| '--category' in $blk } | is-empty)) {
    fail $"work#1978: the unparsable skip must also record its painpoint: ($blocks_c | str join ' | ')"
}

# (c) The registry builder's grammar against the REAL clap parser (the
# shim is position-blind): observation-list-argv's shape must parse.
pin-argvs 'http://127.0.0.1:1' [
    (work_channel observation-list-argv 'http://127.0.0.1:1' '01SMOKE0000000000000000000')
]
rm -rf $guard_tmp

print "evidence-smoke: ok — absence-pins (budgets/diff-walks/blob-inlining/inline-sections deleted, ADR-0051)/sanitize/diff-sort-key/is-loop-path/total/stat-map/mode-changes (pure section + e2e mode-flip arm, work#2128)/integrity/seed-work-files/loop-churn/anomaly-list/worktree/spec-named-paths/classify-rows/planner-brief-tier (brief-named-paths/brief-before-churn/degradation/brief-from-stream, work#1759)/wrapper-pins/channel-resolve-and-claim-integrity/no-op-guard-table (retro sprint 108 K2 + the legitimate-empty-diff arm and its stream label source, work#1994)/no-op-guard-observation-facade (feature-detect + facade transport + envelope, work#1978)/dirty-tag-classification (per-file pull-door tags + integrity dirty count + the e2e incident arm, work#2004) verified"

# Sourcing evidence.nu imports its `def main`; nu auto-invokes it after
# the top level runs — exit explicitly so the smoke never reaches it.
exit 0
